//! Source navigation uses the same parsed declarations as binding. Whitespace,
//! visibility modifiers and lookalikes inside comments cannot change ownership.
use muz_syntax::{Item, SourceFile};
use muz_types::ByteSpan;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeclarationKind {
    Track,
    Bus,
    Patch,
    Part,
    Override,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceDeclaration {
    pub kind: DeclarationKind,
    pub name: String,
    pub name_span: ByteSpan,
    pub span: ByteSpan,
}

impl SourceDeclaration {
    pub fn collect(file: &SourceFile) -> Vec<Self> {
        file.items
            .iter()
            .filter_map(|item| {
                let (kind, ident) = match item {
                    Item::Track(d) => (DeclarationKind::Track, &d.name),
                    Item::Bus(d) => (DeclarationKind::Bus, &d.name),
                    Item::Patch(d) => (DeclarationKind::Patch, &d.name),
                    Item::Part(d) => (DeclarationKind::Part, &d.name),
                    Item::Override(d) => (DeclarationKind::Override, &d.part),
                    _ => return None,
                };
                Some(Self {
                    kind,
                    name: ident.name.clone(),
                    name_span: ident.span,
                    span: item.span(),
                })
            })
            .collect()
    }
}
