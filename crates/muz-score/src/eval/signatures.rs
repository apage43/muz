//! Signature table for the evaluator's builtin functions and value methods.
//!
//! Every builtin call is checked against its row before it runs: unknown or
//! duplicated named arguments, surplus positional arguments, missing required
//! arguments and arguments of the wrong kind are errors.
//!
//! A parameter is written `name:kind`, `name|alias:kind`, or `_name:kind` when
//! it can only be passed positionally. `null` stands for "not given" on an
//! optional parameter.

use super::Value;
use super::errors::EvalErrorKind;
use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

pub struct Sig {
    pub name: &'static str,
    /// Positional parameters, in order.
    pub params: &'static [&'static str],
    /// How many leading parameters must be given.
    pub required: usize,
    /// Parameters that can only be passed by name.
    pub named_only: &'static [&'static str],
    /// Kind accepted for positional arguments past `params`, if any are allowed.
    pub rest: Option<&'static str>,
    /// Accepts any named argument (the implementation validates them).
    pub open_named: bool,
}

macro_rules! sig {
    ($name:literal, [$($p:literal),*], $req:literal) => {
        Sig { name: $name, params: &[$($p),*], required: $req, named_only: &[], rest: None, open_named: false }
    };
    ($name:literal, [$($p:literal),*], $req:literal, named [$($n:literal),*]) => {
        Sig { name: $name, params: &[$($p),*], required: $req, named_only: &[$($n),*], rest: None, open_named: false }
    };
    ($name:literal, [$($p:literal),*], $req:literal, rest $kind:literal) => {
        Sig { name: $name, params: &[$($p),*], required: $req, named_only: &[], rest: Some($kind), open_named: false }
    };
    ($name:literal, [$($p:literal),*], $req:literal, open) => {
        Sig { name: $name, params: &[$($p),*], required: $req, named_only: &[], rest: None, open_named: true }
    };
    ($name:literal, [$($p:literal),*], $req:literal, rest $kind:literal, open) => {
        Sig { name: $name, params: &[$($p),*], required: $req, named_only: &[], rest: Some($kind), open_named: true }
    };
}

/// Builtin functions. Device constructors are checked against their
/// `DeviceSpec` instead and are not listed here.
pub const BUILTINS: &[Sig] = &[
    // Collections
    sig!("len", ["_value:sized"], 1),
    sig!(
        "range",
        ["_start_or_end:num_or_range", "_end:num", "_step:num"],
        1
    ),
    sig!("map", ["_list:any", "_fn:any"], 2),
    sig!("flat_map", ["_list:any", "_fn:any"], 2),
    sig!("filter", ["_list:any", "_fn:any"], 2),
    sig!("fold", ["_list:list", "_init:any", "_fn:fn"], 3),
    sig!("reduce", ["_list:list", "_init:any", "_fn:fn"], 3),
    sig!("sort_by", ["_list:list", "_fn:fn"], 2),
    sig!("group_by", ["_list:list", "_fn:fn"], 2),
    sig!("group_entries", ["_list:list", "_fn:fn"], 2),
    sig!("index_by", ["_list:list", "_fn:fn"], 2),
    sig!("flatten", ["_list:list"], 1),
    sig!("concat", [], 0, rest "any"),
    sig!("zip", ["_a:list", "_b:list"], 2),
    sig!("enumerate", ["_list:list"], 1),
    sig!("reverse", ["_list:list"], 1),
    sig!("take", ["_list:list", "_count:num"], 2),
    sig!("drop", ["_list:list", "_count:num"], 2),
    sig!("slice", ["_list:list", "_start:num", "_end:num"], 1),
    sig!("any", ["_list:list", "_fn:fn"], 2),
    sig!("all", ["_list:list", "_fn:fn"], 2),
    sig!("find", ["_list:list", "_fn:fn"], 2),
    sig!("contains", ["_collection:any", "_item:any"], 2),
    sig!("has_tag", ["_note:record", "_tag:str"], 2),
    sig!("sum", ["_list:list"], 1),
    sig!("join", ["_list:list", "_separator:str"], 1),
    sig!("memo", ["_value:any"], 1),
    sig!("merge", [], 0, rest "record"),
    sig!("keys", ["_record:record"], 1),
    sig!("values", ["_record:record"], 1),
    sig!("has", ["_value:any", "_key:any"], 2),
    sig!("get", ["_value:any", "_key:any", "_default:any"], 2),
    sig!("str", ["_value:any"], 1),
    sig!("int", ["_value:num"], 1),
    sig!("float", ["_value:num"], 1),
    sig!("num", ["_value:num"], 1),
    sig!("ticks", ["_time:num"], 1),
    sig!("format", ["_template:str"], 1, rest "any"),
    // Diagnostics and deterministic randomness
    sig!("warn", ["_message:str"], 1),
    sig!("fail", ["_message:str"], 1),
    sig!("rand", ["_seed:any"], 1, rest "any"),
    // Math
    sig!("min", ["_a:num", "_b:num"], 2, rest "num"),
    sig!("max", ["_a:num", "_b:num"], 2, rest "num"),
    sig!("abs", ["_x:num"], 1),
    sig!("clamp", ["_x:num", "_lo:num", "_hi:num"], 1),
    sig!("clamp_vel", ["_v:num", "_lo:num", "_hi:num"], 1),
    sig!("sin", ["_x:num"], 1),
    sig!("cos", ["_x:num"], 1),
    sig!("tan", ["_x:num"], 1),
    sig!("atan", ["_x:num"], 1),
    sig!("atan2", ["_y:num", "_x:num"], 2),
    sig!("tanh", ["_x:num"], 1),
    sig!("exp", ["_x:num"], 1),
    sig!("exp2", ["_x:num"], 1),
    sig!("log", ["_x:num"], 1),
    sig!("ln", ["_x:num"], 1),
    sig!("log2", ["_x:num"], 1),
    sig!("sqrt", ["_x:num"], 1),
    sig!("pow", ["_base:num", "_exponent:num"], 2),
    sig!("floor", ["_x:num"], 1),
    sig!("ceil", ["_x:num"], 1),
    sig!("round", ["_x:num"], 1),
    sig!("mod", ["_a:num", "_b:num"], 2),
    sig!("midi_to_hz", ["_pitch:pitch"], 1),
    sig!("hz_to_midi", ["_hz:num"], 1),
    sig!("db_to_lin", ["_db:num"], 1),
    sig!("gain_of", ["_db:num"], 1),
    sig!("lin_to_db", ["_gain:num"], 1),
    sig!("db_of", ["_gain:num"], 1),
    sig!("detune", ["_interval:num"], 1),
    sig!("pitch_to_midi", ["_pitch:pitch"], 1),
    sig!("midi_to_pitch", ["_midi:num"], 1),
    // Curves
    sig!("curve", ["_points:list", "interp:str"], 1),
    sig!("curve_value", ["_curve:curve", "_x:num"], 2),
    sig!(
        "curve_integral",
        ["_curve:curve", "_from:num", "_to:num"],
        3
    ),
    sig!("curve_map", ["_curve:curve", "_fn:fn"], 2),
    sig!("curve_add", ["_curve:curve", "_other:num_or_curve"], 2),
    sig!("curve_mul", ["_curve:curve", "_other:num_or_curve"], 2),
    // Procedural impulse responses and audio inspection
    sig!("plate_body_ir", ["_options:record"], 0, named [
        "low_modes:list", "f_lo:num", "f_hi:num", "density:num", "eta_curve:list",
        "direct_ratio:list", "taps:num", "seed:num"
    ]),
    sig!(
        "modal_ir",
        ["modes:list_or_record", "taps|length:num", "direct:num"],
        1
    ),
    sig!(
        "minphase_ir",
        ["points|points_hz_db:list_or_record", "taps:num"],
        1
    ),
    sig!("audio_info", ["path:str"], 1),
    sig!(
        "audio_onsets",
        [
            "path:str",
            "threshold:num",
            "min_gap_s|min_gap:num",
            "max_slices:num"
        ],
        1
    ),
    // Pattern builders and queries
    sig!("note", ["pitch:pitch", "dur:num", "velocity|vel:num"], 1, named [
        "gate:num", "tag:str", "tags:list", "articulation:str", "express:record", "meta:record", "slur:any", "clamp:bool"
    ]),
    sig!("rest", ["dur:num"], 0),
    sig!(
        "chord",
        ["pitches:list", "dur:num", "velocity|vel:num"],
        1,
        named["gate:num"]
    ),
    sig!("seq", [], 0, rest "any"),
    sig!("stack", [], 0, rest "any"),
    sig!("drums", ["lanes:record", "span:num", "voices:record"], 1),
    sig!("cc_event", ["cc:num", "value:num", "at:num"], 2),
    sig!("cc_pattern", ["events:list", "span:num"], 1),
    sig!("bend_event", ["semitones:num", "at:num"], 1),
    sig!("ks_event", ["key:pitch", "at:num"], 1),
    sig!("lane", ["name:str", "curve:curve"], 2),
    sig!("section", ["name:str"], 1),
    sig!("sections", [], 0),
    sig!(
        "at",
        ["section|name:str_or_record", "bar:num", "beat:num"],
        1
    ),
    sig!("harmony", ["section|name:str_or_record", "octave:num"], 1),
    sig!(
        "window",
        ["start:num", "end:num", "ramp:num", "floor_db|floor:num"],
        2,
        named["silent:bool"]
    ),
    sig!("json_encode", ["value:any"], 1),
    sig!("part_lyrics", ["part|pattern:pattern"], 1),
    sig!("span", ["_pattern:pattern"], 1),
    sig!("notes", ["_pattern:pattern"], 1),
    sig!("from_notes", ["_notes:list", "span:num", "clip:bool"], 1),
    sig!("disjoint", ["_a:pattern", "_b:pattern"], 2),
    sig!(
        "no_notes_in",
        ["_pattern:pattern", "start:num", "end:num"],
        3
    ),
    // Performance modifiers
    sig!("gate", ["ratio:num"], 0, named["except:any", "only:any"]),
    sig!("strum", ["_direction_or_step:any", "_step:any"], 0, named [
        "direction:str", "dir:str", "step:num", "time:num", "except:any", "only:any"
    ]),
    sig!(
        "humanize",
        ["timing|time:num", "velocity|vel:num", "seed:num"],
        0,
        named["except:any", "only:any"]
    ),
    sig!(
        "swing",
        ["ratio|amount:num", "grid:num"],
        0,
        named["anchor:str", "phase:num", "except:any", "only:any"]
    ),
    sig!(
        "groove",
        ["timing|offsets:list", "velocities|vel:list", "grid:num"],
        0,
        named["except:any", "only:any"]
    ),
    sig!("displace", ["offset:num"], 0, named["except:any", "only:any"]),
    sig!("pocket", ["offset:num"], 0, named["except:any", "only:any"]),
    sig!(
        "rubato",
        ["amount:num", "period:num"],
        0,
        named["except:any", "only:any"]
    ),
    sig!(
        "flam",
        ["offset:num", "velocity|vel:num"],
        0,
        named["except:any", "only:any"]
    ),
    sig!(
        "roll",
        ["subdivisions|count:num", "start:num", "end:num"],
        0,
        named["except:any", "only:any"]
    ),
    sig!(
        "dynamics",
        ["start|from:num_or_range", "end|to:num"],
        0,
        named["except:any", "only:any"]
    ),
    sig!(
        "pedal",
        ["gap:num", "level|depth:num"],
        0,
        named["cc:num", "except:any", "only:any"]
    ),
    sig!(
        "releases",
        ["offset:num", "velocity|vel:num", "dur|duration:num"],
        0,
        named["except:any", "only:any"]
    ),
    sig!(
        "vibrato",
        ["rate:num", "depth:num", "delay:num"],
        0,
        named["except:any", "only:any"]
    ),
    sig!("slur", ["glide:num"], 0, named["except:any", "only:any"]),
    sig!(
        "accent_bar_start",
        ["boost:num"],
        0,
        named["except:any", "only:any"]
    ),
    sig!(
        "smooth_velocity",
        ["weight:num"],
        0,
        named["except:any", "only:any"]
    ),
    sig!("exempt", ["modifier:any", "classes|except:any"], 2),
    sig!("only", ["modifier:any", "classes|only:any"], 2),
];

/// Device constructors that are resolved by name before the `DeviceSpec` catalogue.
pub const DEVICE_CONSTRUCTORS: &[&str] = &[
    "fx",
    "rack",
    "fx.rack",
    "kit",
    "synth.kit",
    "sampler.sfz",
    "sampler.zones",
    "plugin",
    "clap",
    "vst3",
];

pub const PATTERN_METHODS: &[Sig] = &[
    sig!("gate", ["ratio:num"], 1),
    sig!("express", ["_curves:record"], 0, open),
    sig!("meta", ["_fields:record"], 0, open),
    sig!("tag", ["_tag:str"], 1),
    sig!("transpose", ["semitones:num"], 1),
    sig!("repeat", ["n:num"], 1, named["span:num"]),
    sig!("slice", ["start:num", "end:num"], 1),
    sig!("shift", ["_offset:num"], 1),
    sig!("lane", ["name:str", "curve:curve"], 2),
    sig!("at", ["_offset:num"], 1),
    sig!("scale_vel", ["_factor:num"], 1, named["clamp:bool"]),
    sig!("vel_scale", ["_factor:num"], 1, named["clamp:bool"]),
    sig!("vel", ["_velocity:num"], 1, named["clamp:bool"]),
    sig!("velocity", ["_velocity:num"], 1, named["clamp:bool"]),
    sig!("map_notes", ["_fn:fn"], 1),
    sig!("flat_map_notes", ["_fn:fn"], 1),
    sig!("filter_notes", ["_fn:fn"], 1),
    sig!("with", [], 0, rest "modifiers"),
    sig!("span", [], 0),
    sig!("notes", [], 0),
    sig!("in_range", ["low:pitch", "high:pitch"], 2),
    sig!("fold_octaves", ["low:pitch", "high:pitch"], 2),
    sig!(
        "closest_voicing",
        ["center:pitch", "low:pitch", "high:pitch"],
        0
    ),
    sig!("voice_lead", ["center:pitch", "low:pitch", "high:pitch"], 0),
];

pub const CURVE_METHODS: &[Sig] = &[
    sig!("value", ["_x:num"], 1),
    sig!("at", ["_x:num"], 1),
    sig!("integral", ["_from:num", "_to:num"], 2),
    sig!("map", ["_fn:fn"], 1),
];

pub const STRING_METHODS: &[Sig] = &[
    sig!("len", [], 0),
    sig!("contains", ["_text:str"], 1),
    sig!("starts_with", ["_text:str"], 1),
    sig!("ends_with", ["_text:str"], 1),
    sig!("split", ["_separator:str"], 0),
    sig!("replace", ["_from:str", "_to:str"], 2),
    sig!("trim", [], 0),
    sig!("to_lower", [], 0),
    sig!("to_upper", [], 0),
];

pub const DEVICE_METHODS: &[Sig] = &[sig!("id", ["id:str"], 1), sig!("with", [], 0, open)];

/// Pattern methods that can also be called as `name(pattern, ...)`.
pub const PATTERN_FUNCTION_FORMS: &[&str] = &[
    "gate",
    "slice",
    "transpose",
    "repeat",
    "express",
    "meta",
    "tag",
    "scale_vel",
    "vel_scale",
    "map_notes",
    "flat_map_notes",
    "filter_notes",
];

pub fn builtin(name: &str) -> Option<&'static Sig> {
    static INDEX: OnceLock<HashMap<&'static str, &'static Sig>> = OnceLock::new();
    INDEX
        .get_or_init(|| BUILTINS.iter().map(|s| (s.name, s)).collect())
        .get(name)
        .copied()
}

pub fn method(table: &'static [Sig], name: &str) -> Option<&'static Sig> {
    table.iter().find(|s| s.name == name)
}

struct Param<'a> {
    names: &'a str,
    kind: &'a str,
    positional_only: bool,
}

impl<'a> Param<'a> {
    fn parse(spec: &'a str) -> Self {
        let (names, kind) = spec.split_once(':').unwrap_or((spec, "any"));
        let positional_only = names.starts_with('_');
        Self {
            names: names.trim_start_matches('_'),
            kind,
            positional_only,
        }
    }

    fn canonical(&self) -> &'a str {
        self.names.split('|').next().unwrap_or(self.names)
    }

    fn accepts_name(&self, name: &str) -> bool {
        !self.positional_only && self.names.split('|').any(|n| n == name)
    }
}

/// Names of the parameters of `sig` whose kind is `kind`, for callers that
/// coerce arguments before checking them.
pub fn params_of_kind(sig: &Sig, kind: &str) -> Vec<(usize, Vec<&'static str>)> {
    sig.params
        .iter()
        .enumerate()
        .filter_map(|(i, spec)| {
            let p = Param::parse(spec);
            (p.kind == kind).then(|| {
                let names = if p.positional_only {
                    Vec::new()
                } else {
                    p.names.split('|').collect()
                };
                (i, names)
            })
        })
        .collect()
}

fn kind_matches(kind: &str, v: &Value) -> bool {
    match kind {
        "bool" => matches!(v, Value::Bool(_)),
        "num" => matches!(v, Value::Num { .. } | Value::Bool(_)),
        "str" => matches!(v, Value::Str(_)),
        "list" => matches!(v, Value::List(_)),
        "record" => matches!(v, Value::Record(_)),
        "fn" => matches!(v, Value::Closure(_)),
        "pattern" => matches!(v, Value::Pattern(_)),
        "curve" => matches!(v, Value::Curve(_)),
        "pitch" => v.as_pitch_midi().is_some(),
        "sized" => matches!(
            v,
            Value::List(_) | Value::Record(_) | Value::Str(_) | Value::Pattern(_)
        ),
        "num_or_range" => matches!(v, Value::Num { .. } | Value::Range { .. }),
        "num_or_curve" => matches!(v, Value::Num { .. } | Value::Curve(_)),
        "list_or_record" => matches!(v, Value::List(_) | Value::Record(_)),
        "str_or_record" => matches!(v, Value::Str(_) | Value::Record(_)),
        "modifiers" => matches!(v, Value::Modifier(_) | Value::List(_)),
        _ => true,
    }
}

fn kind_label(kind: &str) -> &'static str {
    match kind {
        "bool" => "a bool",
        "num" => "a number",
        "str" => "a string",
        "list" => "a list",
        "record" => "a record",
        "fn" => "a function",
        "pattern" => "a pattern",
        "curve" => "a curve",
        "pitch" => "a pitch",
        "sized" => "a list, record, string or pattern",
        "num_or_range" => "a number or range",
        "num_or_curve" => "a number or curve",
        "list_or_record" => "a list or record",
        "str_or_record" => "a section name or section record",
        "modifiers" => "a modifier",
        _ => "a value",
    }
}

/// Checks one call against `sig`. `callee` is the name shown in errors.
pub fn check_call(
    sig: &Sig,
    callee: &str,
    pos: &[Value],
    named: &BTreeMap<String, Value>,
) -> Result<(), EvalErrorKind> {
    // Parsed where it is used: most calls pass a few positional arguments, and this
    // runs for every builtin call.
    let params = sig.params;
    let mistyped = |name: &str, kind: &str, v: &Value| EvalErrorKind::ArgumentType {
        callee: callee.to_owned(),
        name: name.to_owned(),
        expected: kind_label(kind),
        found: v.type_name(),
    };

    if pos.len() > params.len() && sig.rest.is_none() {
        return Err(EvalErrorKind::TooManyArguments {
            callee: callee.to_owned(),
            max: params.len(),
            found: pos.len(),
        });
    }

    let mut given = vec![false; params.len()];
    for (i, v) in pos.iter().enumerate() {
        match params.get(i).map(|spec| Param::parse(spec)) {
            Some(p) => {
                let absent = matches!(v, Value::Null) && i >= sig.required;
                if !absent {
                    given[i] = true;
                    if !kind_matches(p.kind, v) {
                        return Err(mistyped(p.canonical(), p.kind, v));
                    }
                }
            }
            None => {
                let kind = sig.rest.unwrap_or("any");
                if !kind_matches(kind, v) {
                    return Err(mistyped(&format!("argument {}", i + 1), kind, v));
                }
            }
        }
    }

    for (name, v) in named {
        if let Some((i, p)) = params
            .iter()
            .map(|spec| Param::parse(spec))
            .enumerate()
            .find(|(_, p)| p.accepts_name(name))
        {
            let absent = matches!(v, Value::Null) && i >= sig.required;
            if given[i] {
                return Err(EvalErrorKind::DuplicateArgument {
                    callee: callee.to_owned(),
                    name: name.clone(),
                });
            }
            if !absent {
                given[i] = true;
                if !kind_matches(p.kind, v) {
                    return Err(mistyped(name, p.kind, v));
                }
            }
        } else if let Some(p) = sig
            .named_only
            .iter()
            .map(|spec| Param::parse(spec))
            .find(|p| p.accepts_name(name))
        {
            if !matches!(v, Value::Null) && !kind_matches(p.kind, v) {
                return Err(mistyped(name, p.kind, v));
            }
        } else if !sig.open_named {
            let accepted = params
                .iter()
                .chain(sig.named_only)
                .map(|spec| Param::parse(spec))
                .filter(|p| !p.positional_only)
                .flat_map(|p| p.names.split('|'))
                .map(str::to_owned)
                .collect();
            return Err(EvalErrorKind::UnknownArgument {
                callee: callee.to_owned(),
                name: name.clone(),
                accepted,
            });
        }
    }

    if let Some(i) = (0..sig.required.min(params.len())).find(|&i| !given[i]) {
        return Err(EvalErrorKind::MissingArgument {
            callee: callee.to_owned(),
            name: Param::parse(params[i]).canonical().to_owned(),
        });
    }
    Ok(())
}

/// Every callable builtin name, for "did you mean" suggestions.
pub fn builtin_names() -> impl Iterator<Item = &'static str> {
    BUILTINS
        .iter()
        .map(|s| s.name)
        .chain(DEVICE_CONSTRUCTORS.iter().copied())
}

#[cfg(test)]
#[allow(non_snake_case)]
mod S_eval_tests {
    use super::super::{CurveVal, Evaluator, PatternVal, Scope};
    use super::*;
    use std::path::PathBuf;

    /// A row without an implementation would surface as "unknown function" at
    /// run time; a row is implemented when calling it gets past name lookup.
    #[test]
    fn every_signature_row_has_an_implementation() {
        let mut eval = Evaluator::new(PathBuf::from("."));
        let parsed = muz_syntax::parse("probe.mz", "let identity = fn(x) => x\n");
        let Some(muz_syntax::Item::Let(ld)) = parsed.file.items.first() else {
            panic!("probe source should parse to one `let`");
        };
        let identity = eval.eval_expr(&ld.value, &Scope::new()).expect("lambda");
        // One argument of the right kind per required parameter, so the call
        // gets past the signature check and reaches the implementation.
        let sample = |kind: &str| match kind {
            "bool" => Value::Bool(false),
            "str" | "str_or_record" => Value::Str("a".to_owned()),
            "list" | "sized" | "list_or_record" | "modifiers" => Value::list(Vec::new()),
            "record" => Value::record(BTreeMap::new()),
            "fn" => identity.clone(),
            "pattern" => Value::pattern(PatternVal::default()),
            "curve" => Value::curve(CurveVal {
                points: vec![(0.0, 0.0)],
                interp: Default::default(),
                x_dim: Default::default(),
                y_dim: Default::default(),
            }),
            _ => Value::num(60.0),
        };
        for sig in BUILTINS {
            let args: Vec<Value> = sig.params[..sig.required]
                .iter()
                .map(|spec| sample(Param::parse(spec).kind))
                .collect();
            if let Err(message) = eval.eval_builtin(sig.name, args, BTreeMap::new()) {
                assert!(
                    !message.contains("unknown function") && !message.contains("is missing"),
                    "builtin `{}` has a signature row but no implementation: {message}",
                    sig.name
                );
            }
        }
        let device = eval
            .eval_builtin(
                "fx",
                vec![Value::Str("fx.gain".to_owned())],
                BTreeMap::new(),
            )
            .expect("fx.gain builds");
        let receivers = [
            (PATTERN_METHODS, Value::pattern(PatternVal::default())),
            (
                CURVE_METHODS,
                Value::curve(CurveVal {
                    points: vec![(0.0, 0.0)],
                    interp: Default::default(),
                    x_dim: Default::default(),
                    y_dim: Default::default(),
                }),
            ),
            (STRING_METHODS, Value::Str("text".to_owned())),
            (DEVICE_METHODS, device),
        ];
        for (table, receiver) in receivers {
            for sig in table {
                if let Err(message) =
                    eval.eval_method(receiver.clone(), sig.name, Vec::new(), BTreeMap::new())
                {
                    assert!(
                        !message.contains("is not implemented"),
                        "method `{}` has a signature row but no implementation: {message}",
                        sig.name
                    );
                }
            }
        }
        for name in PATTERN_FUNCTION_FORMS {
            assert!(method(PATTERN_METHODS, name).is_some(), "{name}");
        }
    }

    #[test]
    fn signature_rows_are_unique_and_well_formed() {
        let mut seen = std::collections::BTreeSet::new();
        for sig in BUILTINS {
            assert!(seen.insert(sig.name), "duplicate row `{}`", sig.name);
            assert!(sig.required <= sig.params.len(), "{}", sig.name);
            for spec in sig.params.iter().chain(sig.named_only) {
                let p = Param::parse(spec);
                assert!(!p.names.is_empty(), "{spec}");
                assert!(
                    p.kind == "any" || kind_label(p.kind) != "a value",
                    "unknown kind in {spec}"
                );
            }
        }
    }
}
