//! The local names an expression is evaluated with.

use super::Value;
use std::collections::BTreeMap;
use std::rc::Rc;

/// Local bindings, innermost first. Scopes share their outer bindings, so entering a
/// block, calling a function and capturing a closure cost the names they add and not
/// the names already visible.
#[derive(Clone, Debug, Default)]
pub struct Scope(Option<Rc<Binding>>);

#[derive(Debug)]
struct Binding {
    name: String,
    value: Value,
    outer: Scope,
}

impl Scope {
    pub fn new() -> Self {
        Self::default()
    }

    /// Binds `name`, hiding any outer binding of the same name. Clones taken
    /// earlier keep what they had.
    pub fn insert(&mut self, name: String, value: Value) {
        let outer = std::mem::take(self);
        self.0 = Some(Rc::new(Binding { name, value, outer }));
    }

    pub fn get(&self, name: &str) -> Option<&Value> {
        let mut at = self.0.as_deref();
        while let Some(binding) = at {
            if binding.name == name {
                return Some(&binding.value);
            }
            at = binding.outer.0.as_deref();
        }
        None
    }

    pub fn contains_key(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// The bindings in force, by name; hidden ones are left out.
    pub fn visible(&self) -> BTreeMap<&str, &Value> {
        let mut out = BTreeMap::new();
        let mut at = self.0.as_deref();
        while let Some(binding) = at {
            out.entry(binding.name.as_str()).or_insert(&binding.value);
            at = binding.outer.0.as_deref();
        }
        out
    }
}

/// Unlinks the chain in a loop: a long one would otherwise recurse once per binding.
impl Drop for Binding {
    fn drop(&mut self) {
        let mut next = self.outer.0.take();
        while let Some(binding) = next {
            next = Rc::try_unwrap(binding)
                .ok()
                .and_then(|mut binding| binding.outer.0.take());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(scope: &Scope, name: &str) -> Option<f64> {
        match scope.get(name) {
            Some(Value::Num { value, .. }) => Some(*value),
            _ => None,
        }
    }

    #[test]
    fn inner_names_hide_outer_ones_and_leave_clones_alone() {
        let mut outer = Scope::new();
        outer.insert("a".into(), Value::num(1.0));
        outer.insert("b".into(), Value::num(2.0));
        let mut inner = outer.clone();
        inner.insert("a".into(), Value::num(3.0));

        assert_eq!(number(&outer, "a"), Some(1.0));
        assert_eq!(number(&inner, "a"), Some(3.0));
        assert_eq!(number(&inner, "b"), Some(2.0));
        assert!(!inner.contains_key("c"));
        let visible = inner.visible();
        assert_eq!(visible.keys().copied().collect::<Vec<_>>(), ["a", "b"]);
        assert!(matches!(visible["a"], Value::Num { value, .. } if *value == 3.0));
    }

    #[test]
    fn a_long_chain_drops_without_recursing() {
        let mut scope = Scope::new();
        for i in 0..1_000_000 {
            scope.insert("x".into(), Value::num(f64::from(i)));
        }
        drop(scope);
    }
}
