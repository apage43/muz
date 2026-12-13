use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
};

use muz_types::SfzProgramOptions;
use std::collections::{BTreeMap, HashSet};
pub(super) type Opcodes = BTreeMap<String, String>;
#[derive(Clone)]
pub(super) struct SourceRegion {
    pub range: crate::KeyRange,
    pub path: PathBuf,
    pub ops: Opcodes,
    pub group_id: usize,
    /// The `<region>` header (or, for directory programs, the sample file) it was read from.
    pub origin: SourceLine,
}
// Resolve inherited note bounds once, before either profiling or decoding.
// A malformed value must not silently widen the static coverage map.
fn key_range(op: &Opcodes, origin: &SourceLine) -> io::Result<crate::KeyRange> {
    let bad = |k: &str, v: &str| origin.error(SfzParseErrorKind::BadValue, format!("{k}={v}"));
    let pitch = |k: &str| {
        op.get(k)
            .filter(|v| v.as_str() != "-1")
            .map(|v| key(v).ok_or_else(|| bad(k, v)))
            .transpose()
    };
    let velocity = |k: &str, default: u32| {
        op.get(k)
            .map_or(Ok(default), |v| v.parse().map_err(|_| bad(k, v)))
    };
    let fixed = pitch("key")?;
    let lokey = fixed.or(pitch("lokey")?).unwrap_or(0);
    let hikey = fixed.or(pitch("hikey")?).unwrap_or(127);
    if hikey < lokey {
        return Err(origin.error(
            SfzParseErrorKind::BadValue,
            format!("lokey={lokey} hikey={hikey}"),
        ));
    }
    Ok(crate::KeyRange {
        lokey,
        hikey,
        lovel: velocity("lovel", 0)?.min(127) as u8,
        hivel: velocity("hivel", 127)?.min(127) as u8,
    })
}

/// A place in SFZ source: file (`None` for inline text), one-based line (0 when the error is
/// not tied to a line) and the text found there.
#[derive(Clone, Debug, Default)]
pub(super) struct SourceLine {
    pub path: Option<PathBuf>,
    pub line: usize,
    pub text: String,
}
impl SourceLine {
    /// A located error at this place; `text` is the offending source text.
    pub(super) fn error(&self, kind: SfzParseErrorKind, text: impl Into<String>) -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            SfzParseError {
                kind,
                path: self.path.clone(),
                line: self.line,
                text: text.into(),
            },
        )
    }
}
pub(super) struct Program {
    /// The file or directory the program was loaded from; `None` for inline text.
    pub source: Option<PathBuf>,
    pub regions: Vec<SourceRegion>,
    pub cc: [Option<f32>; 128],
    pub labels: BTreeMap<u8, String>,
    pub curves: BTreeMap<u16, Vec<f32>>,
    /// Every SFZ source file read from disk (the program and its includes).
    pub files: Vec<PathBuf>,
}
impl Program {
    pub(super) fn require_regions(&self) -> io::Result<()> {
        if self.regions.is_empty() {
            let source = SourceLine {
                path: self.source.clone(),
                ..Default::default()
            };
            return Err(source.error(SfzParseErrorKind::NoRegions, ""));
        }
        Ok(())
    }
}
impl Default for Program {
    fn default() -> Self {
        let cc = [None; 128];
        Self {
            source: None,
            regions: vec![],
            cc,
            labels: BTreeMap::new(),
            curves: BTreeMap::new(),
            files: Vec::new(),
        }
    }
}
/// What went wrong while reading SFZ source text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SfzParseErrorKind {
    /// A line that is neither a header, an `opcode=value` pair, nor a directive.
    MalformedLine,
    /// A `$NAME` reference with no `#define`.
    UndefinedDefine,
    /// An `#include` whose file does not exist.
    IncludeNotFound,
    /// An `#include` that includes itself, or nesting deeper than 64 files.
    IncludeCycle,
    /// A `<region>` without a `sample` opcode.
    MissingSample,
    /// An opcode value that is not valid for its opcode: a `<control>` or `<curve>` number, or
    /// a region opcode (key name, loop mode, trigger, controller route and the like).
    BadValue,
    /// A program, or a sample directory, that defines no playable region.
    NoRegions,
    /// A `/*` comment that is never closed.
    UnterminatedComment,
    /// More than 64 MiB of source text or 65,536 regions.
    TooLarge,
}

/// A located SFZ source error, carried inside the `io::Error` the loaders return
/// (`err.get_ref().and_then(|e| e.downcast_ref::<SfzParseError>())`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SfzParseError {
    pub kind: SfzParseErrorKind,
    /// The file being read; `None` for inline program text.
    pub path: Option<PathBuf>,
    /// One-based line number within `path`; for a region opcode value error, the line of the
    /// `<region>` header (the opcode may be inherited from an enclosing header). 0 when the
    /// error is not tied to a line.
    pub line: usize,
    /// The offending source text, comments stripped: the line, or the `opcode=value` pair (or
    /// the compiler's message naming it) for an opcode value error.
    pub text: String,
}

impl std::fmt::Display for SfzParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self.kind {
            SfzParseErrorKind::MalformedLine => "malformed line",
            SfzParseErrorKind::UndefinedDefine => "undefined #define",
            SfzParseErrorKind::IncludeNotFound => "include not found",
            SfzParseErrorKind::IncludeCycle => "recursive include",
            SfzParseErrorKind::MissingSample => "region without sample",
            SfzParseErrorKind::BadValue => "invalid value",
            SfzParseErrorKind::UnterminatedComment => "unterminated comment",
            SfzParseErrorKind::TooLarge => "program too large",
            SfzParseErrorKind::NoRegions => "no regions",
        };
        let path = self
            .path
            .as_deref()
            .map_or_else(|| "<inline>".into(), |p| p.display().to_string());
        write!(f, "{path}:{}: {what}: `{}`", self.line, self.text)
    }
}

impl std::error::Error for SfzParseError {}

/// A region's sample file that could not be read, carried inside the `io::Error` the loaders
/// return (`err.get_ref().and_then(|e| e.downcast_ref::<SfzSampleError>())`). The `io::Error`
/// keeps the read failure's kind, so a sample that is not installed stays `NotFound`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SfzSampleError {
    /// The sample file, as the region's `sample` opcode resolves it.
    pub sample: PathBuf,
    /// The SFZ file of the first `<region>` header that uses this sample (`None` for inline
    /// program text); for a sample directory, the sample file itself.
    pub region_file: Option<PathBuf>,
    /// One-based line of that `<region>` header (0 for a sample directory).
    pub region_line: usize,
    pub kind: io::ErrorKind,
}

impl std::fmt::Display for SfzSampleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cannot read sample `{}` ({})",
            self.sample.display(),
            self.kind
        )?;
        match &self.region_file {
            Some(file) if self.region_line > 0 => {
                write!(
                    f,
                    " for the region at {}:{}",
                    file.display(),
                    self.region_line
                )
            }
            _ => Ok(()),
        }
    }
}

impl std::error::Error for SfzSampleError {}

pub(super) fn key(s: &str) -> Option<u8> {
    if let Ok(n) = s.parse::<u8>() {
        return (n < 128).then_some(n);
    }
    let lower = s.to_ascii_lowercase();
    let mut chars = lower.chars();
    let n = match chars.next()?.to_ascii_lowercase() {
        'c' => 0,
        'd' => 2,
        'e' => 4,
        'f' => 5,
        'g' => 7,
        'a' => 9,
        'b' => 11,
        _ => return None,
    };
    let rem = chars.as_str();
    let (acc, oct) = if let Some(o) = rem.strip_prefix('#') {
        (1, o)
    } else if let Some(o) = rem.strip_prefix('b') {
        (-1, o)
    } else {
        (0, rem)
    };
    let pitch = (i32::from(oct.parse::<i16>().ok()?) + 1) * 12 + n + acc;
    (0..128).contains(&pitch).then_some(pitch as u8)
}
fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
/// Marker the line loop turns into `SfzParseErrorKind::UndefinedDefine`.
#[derive(Debug)]
struct UndefinedDefine;
impl std::fmt::Display for UndefinedDefine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("undefined #define")
    }
}
impl std::error::Error for UndefinedDefine {}
fn undefined_define() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, UndefinedDefine)
}
fn expand(s: &str, defs: &HashMap<String, String>) -> io::Result<String> {
    let mut rest = s;
    let mut out = String::new();
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = 1 + rest[1..]
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        let name = &rest[..end];
        out.push_str(defs.get(name).ok_or_else(undefined_define)?);
        rest = &rest[end..];
    }
    out.push_str(rest);
    Ok(out)
}
fn strip_comments(line: &str, block: &mut bool) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    let mut quote = false;
    while i < chars.len() {
        if *block {
            if chars.get(i..i + 2) == Some(&['*', '/']) {
                *block = false;
                i += 2
            } else {
                i += 1
            }
            continue;
        }
        if chars[i] == '"' {
            quote = !quote;
        }
        if !quote && chars.get(i..i + 2) == Some(&['/', '/']) {
            break;
        }
        if !quote && chars.get(i..i + 2) == Some(&['/', '*']) {
            *block = true;
            i += 2;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}
pub fn clean_path(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if result.file_name().is_some_and(|s| s == "..")
                    || (!result.pop() && !result.has_root())
                {
                    result.push("..");
                }
            }
            _ => result.push(component.as_os_str()),
        }
    }
    result
}
fn tokenize(line: &str) -> io::Result<Vec<String>> {
    let bytes = line.as_bytes();
    let mut starts = Vec::new();
    let mut quoted = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            quoted = !quoted;
            i += 1;
            continue;
        }
        if !quoted
            && (bytes[i] == b'<'
                || ((i == 0 || bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b'>')
                    && bytes[i].is_ascii_alphabetic()))
        {
            if bytes[i] == b'<' {
                starts.push(i);
                if let Some(end) = line[i..].find('>') {
                    i += end + 1;
                    continue;
                } else {
                    return Err(invalid());
                }
            }
            let mut end = i;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1
            }
            if bytes.get(end) == Some(&b'=') {
                starts.push(i)
            }
        }
        i += 1;
    }
    if quoted {
        return Err(invalid());
    }
    if starts.first() != Some(&0) {
        return Err(invalid());
    }
    let mut tokens = Vec::new();
    for (n, start) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(line.len());
        let token = line[*start..end].trim();
        if token.starts_with('<') {
            let close = token.find('>').unwrap();
            tokens.push(token[..=close].into());
            if !token[close + 1..].trim().is_empty() {
                return Err(invalid());
            }
        } else {
            tokens.push(token.into())
        }
    }
    Ok(tokens)
}
pub(super) fn case_path(p: &Path) -> PathBuf {
    if p.exists() {
        return p.to_owned();
    }
    let Some(parent) = p.parent() else {
        return p.to_owned();
    };
    let parent = case_path(parent);
    p.file_name()
        .and_then(|name| {
            std::fs::read_dir(parent)
                .ok()?
                .flatten()
                .find(|entry| entry.file_name().eq_ignore_ascii_case(name))
                .map(|e| e.path())
        })
        .unwrap_or_else(|| p.into())
}
pub(super) type SourceVisitor<'a> = &'a mut dyn FnMut(&Path, &str, bool);

struct Parser<'a, 'v> {
    visitor: Option<SourceVisitor<'v>>,
    root: &'a Path,
    options: &'a SfzProgramOptions,
    defs: HashMap<String, String>,
    stack: HashSet<PathBuf>,
    bytes: usize,
    group_id: usize,
    levels: [Opcodes; 4],
    section: String,
    base: PathBuf,
    curve: Opcodes,
    program: Program,
    file: Option<PathBuf>,
    line: usize,
    text: String,
    /// The most recent section header, for errors raised when its section closes.
    header: SourceLine,
}
impl Parser<'_, '_> {
    fn error(&self, kind: SfzParseErrorKind) -> io::Error {
        self.error_at(kind, self.line, &self.text)
    }
    fn error_at(&self, kind: SfzParseErrorKind, line: usize, text: &str) -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            SfzParseError {
                kind,
                path: self.file.clone(),
                line,
                text: text.into(),
            },
        )
    }
    fn level(&self) -> Option<usize> {
        ["<global>", "<master>", "<group>", "<region>"]
            .iter()
            .position(|s| *s == self.section)
    }
    fn finish(&mut self) -> io::Result<()> {
        if self.section == "<region>" {
            let ops = std::mem::take(&mut self.levels[3]);
            let Some(sample) = ops.get("sample") else {
                let header = &self.header;
                return Err(header.error(SfzParseErrorKind::MissingSample, header.text.clone()));
            };
            let path = if sample == "*silence" {
                PathBuf::new()
            } else {
                clean_path(&self.base.join(sample.trim_matches('"').replace('\\', "/")))
            };
            if self.program.regions.len() >= 65536 {
                return Err(self.error(SfzParseErrorKind::TooLarge));
            }
            self.program.regions.push(SourceRegion {
                range: key_range(&ops, &self.header)?,
                path,
                ops,
                group_id: self.group_id,
                origin: self.header.clone(),
            });
        } else if self.section == "<curve>" {
            // Curve errors surface when the next header closes the section: name the `<curve>`.
            let bad = |text: String| self.header.error(SfzParseErrorKind::BadValue, text);
            let index = self.curve.remove("curve_index");
            let id = index
                .as_deref()
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| bad(format!("curve_index={}", index.as_deref().unwrap_or(""))))?;
            let mut points = BTreeMap::from([(0usize, 0f32), (127, 1.)]);
            for (k, v) in std::mem::take(&mut self.curve) {
                if let Some(n) = k.strip_prefix('v') {
                    let point = n.parse::<usize>().ok().zip(v.parse::<f32>().ok());
                    let Some((i, v)) = point.filter(|&(i, v)| i <= 127 && v.is_finite()) else {
                        return Err(bad(format!("{k}={v}")));
                    };
                    points.insert(i, v);
                }
            }
            let mut table = vec![0.; 128];
            let points = points.into_iter().collect::<Vec<_>>();
            for pair in points.windows(2) {
                let ((a, x), (b, y)) = (pair[0], pair[1]);
                for (i, v) in (a..=b).zip(&mut table[a..=b]) {
                    *v = x + (y - x) * (i - a) as f32 / (b - a) as f32
                }
            }
            self.program.curves.insert(id, table);
        }
        Ok(())
    }
    fn overlay(&self, p: &Path) -> Option<&String> {
        let key = p.strip_prefix(self.root).unwrap_or(p).to_str()?;
        self.options
            .source_overlays
            .get(key)
            .or_else(|| self.options.source_overlays.get(p.to_str()?))
    }
    fn file(&mut self, p: &Path) -> io::Result<()> {
        let p = case_path(&clean_path(p));
        let identity = p.canonicalize().unwrap_or_else(|_| p.clone());
        if self.stack.len() >= 64 || !self.stack.insert(identity.clone()) {
            return Err(self.error(SfzParseErrorKind::IncludeCycle));
        }
        let text = match self.overlay(&p) {
            Some(src) => src.clone(),
            None => {
                let text = std::fs::read_to_string(&p)
                    .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", p.display())))?;
                self.program.files.push(p.clone());
                text
            }
        };
        let overlay = self.overlay(&p).is_some();
        if let Some(visit) = &mut self.visitor {
            visit(&p, &text, overlay);
        }
        let outer = (
            self.file.replace(p.clone()),
            self.line,
            std::mem::take(&mut self.text),
        );
        self.line = 0;
        self.source(&text, p.parent().unwrap_or(self.root))?;
        (self.file, self.line, self.text) = outer;
        self.stack.remove(&identity);
        Ok(())
    }
    fn source(&mut self, src: &str, dir: &Path) -> io::Result<()> {
        self.bytes = self
            .bytes
            .checked_add(src.len())
            .filter(|n| *n <= 64 * 1024 * 1024)
            .ok_or_else(|| self.error(SfzParseErrorKind::TooLarge))?;
        let mut block = false;
        let mut block_start = (0, String::new());
        for (number, line) in src.trim_start_matches('\u{feff}').lines().enumerate() {
            let in_block = block;
            let line = strip_comments(line, &mut block);
            if block && !in_block {
                block_start = (number + 1, line.trim().to_string());
            }
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            self.line = number + 1;
            self.text = line.into();
            // Errors raised without a location become a malformed-line error at this line.
            self.statement(line, dir).map_err(|e| {
                if e.get_ref().is_some_and(|e| e.is::<UndefinedDefine>()) {
                    self.error(SfzParseErrorKind::UndefinedDefine)
                } else if e.kind() == io::ErrorKind::InvalidData && e.get_ref().is_none() {
                    self.error(SfzParseErrorKind::MalformedLine)
                } else {
                    e
                }
            })?;
        }
        if block {
            let (line, text) = block_start;
            return Err(self.error_at(SfzParseErrorKind::UnterminatedComment, line, &text));
        }
        Ok(())
    }
    fn statement(&mut self, line: &str, dir: &Path) -> io::Result<()> {
        {
            if let Some(rest) = line.strip_prefix("#define") {
                let (key, v) = rest
                    .trim()
                    .split_once(char::is_whitespace)
                    .unwrap_or((rest.trim(), ""));
                if !self.options.defines.contains_key(key)
                    && !self
                        .options
                        .defines
                        .contains_key(key.trim_start_matches('$'))
                {
                    self.defs.insert(key.into(), expand(v.trim(), &self.defs)?);
                }
                return Ok(());
            }
            let line = expand(line, &self.defs)?;
            if let Some(rest) = line.strip_prefix("#include") {
                let name = rest.trim().trim_matches('"').replace('\\', "/");
                let p = [dir, self.root, &self.base]
                    .map(|d| clean_path(&d.join(&name)))
                    .into_iter()
                    .find(|p| self.overlay(p).is_some() || case_path(p).is_file())
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::NotFound,
                            SfzParseError {
                                kind: SfzParseErrorKind::IncludeNotFound,
                                path: self.file.clone(),
                                line: self.line,
                                text: self.text.clone(),
                            },
                        )
                    })?;
                self.file(&p)?;
                return Ok(());
            }
            for token in tokenize(&line)? {
                if token.starts_with('<') {
                    self.finish()?;
                    self.section = token.to_ascii_lowercase();
                    self.header = SourceLine {
                        path: self.file.clone(),
                        line: self.line,
                        text: self.text.clone(),
                    };
                    if let Some(n) = self.level() {
                        if n < 3 {
                            self.group_id += 1;
                        }
                        let inherited = if n == 0 {
                            Opcodes::new()
                        } else {
                            self.levels[n - 1].clone()
                        };
                        self.levels[n..].fill(inherited);
                    }
                } else if let Some((k, v)) = token.split_once('=') {
                    let k = k.trim().to_ascii_lowercase();
                    let v = v.trim().trim_matches('"');
                    if let Some(n) = self.level() {
                        for scope in &mut self.levels[n..] {
                            scope.insert(k.clone(), v.into());
                        }
                    } else if self.section == "<curve>" {
                        self.curve.insert(k, v.into());
                    } else if self.section == "<control>" {
                        if k == "default_path" {
                            self.base =
                                clean_path(&self.root.join(v.trim_matches('"').replace('\\', "/")))
                        } else if let Some(n) = k
                            .strip_prefix("set_cc")
                            .and_then(|n| n.parse::<usize>().ok())
                            .filter(|i| *i < 128)
                        {
                            self.program.cc[n] = Some(
                                v.parse::<f32>()
                                    .map_err(|_| self.error(SfzParseErrorKind::BadValue))?
                                    .clamp(0., 127.)
                                    / 127.,
                            );
                        } else if let Some(n) = k
                            .strip_prefix("set_hdcc")
                            .and_then(|n| n.parse::<usize>().ok())
                            .filter(|i| *i < 128)
                        {
                            self.program.cc[n] = Some(
                                v.parse::<f32>()
                                    .map_err(|_| self.error(SfzParseErrorKind::BadValue))?
                                    .clamp(0., 1.),
                            );
                        } else if let Some(n) =
                            k.strip_prefix("label_cc").and_then(|n| n.parse().ok())
                        {
                            self.program.labels.insert(n, v.into());
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
pub(super) fn parse(
    path: Option<&Path>,
    text: &str,
    root: &Path,
    opts: &SfzProgramOptions,
) -> io::Result<Program> {
    parse_with_sources(path, text, root, opts, None)
}

pub(super) fn parse_with_sources<'a>(
    path: Option<&Path>,
    text: &str,
    root: &'a Path,
    opts: &'a SfzProgramOptions,
    visitor: Option<SourceVisitor<'_>>,
) -> io::Result<Program> {
    let mut p = Parser {
        visitor,
        root,
        options: opts,
        defs: opts
            .defines
            .iter()
            .map(|(k, v)| (format!("${}", k.trim_start_matches('$')), v.clone()))
            .collect(),
        stack: HashSet::new(),
        bytes: 0,
        group_id: 0,
        levels: Default::default(),
        section: String::new(),
        base: root.into(),
        curve: Default::default(),
        program: Default::default(),
        file: None,
        line: 0,
        text: String::new(),
        header: SourceLine::default(),
    };
    if let Some(path) = path {
        p.file(path)?
    } else {
        p.source(text, root)?
    }
    p.finish()?;
    p.program.source = path.map(Path::to_path_buf);
    Ok(p.program)
}
pub(super) fn directory(dir: &Path) -> io::Result<Program> {
    let mut roots = Vec::new();
    for ent in std::fs::read_dir(dir)? {
        let path = ent?.path();
        if !path.extension().and_then(|x| x.to_str()).is_some_and(|x| {
            ["wav", "flac", "wv"]
                .iter()
                .any(|e| x.eq_ignore_ascii_case(e))
        }) {
            continue;
        }
        let stem = path.file_stem().and_then(|x| x.to_str()).unwrap_or("");
        let root = stem
            .split(['_', ' ', '.'])
            .rev()
            .find_map(key)
            .or_else(|| stem.split('-').rev().find_map(key));
        if let Some(root) = root {
            roots.push((root, path));
        }
    }
    roots.sort();
    let mut regions = Vec::with_capacity(roots.len());
    let mut low = 0;
    let mut start = 0;
    while start < roots.len() {
        let root = roots[start].0;
        let count = roots[start..].partition_point(|(pitch, _)| *pitch == root);
        let end = start + count;
        let high = roots.get(end).map_or(127, |(next, _)| {
            ((u16::from(root) + u16::from(*next)) / 2) as u8
        });
        for (i, (_, path)) in roots[start..end].iter().enumerate() {
            regions.push(SourceRegion {
                range: crate::KeyRange {
                    lokey: low,
                    hikey: high,
                    lovel: 0,
                    hivel: 127,
                },
                path: path.clone(),
                group_id: start,
                origin: SourceLine {
                    path: Some(path.clone()),
                    ..Default::default()
                },
                ops: [
                    ("pitch_keycenter", root as u32),
                    ("lokey", low as u32),
                    ("hikey", high as u32),
                    ("seq_length", count as u32),
                    ("seq_position", i as u32 + 1),
                ]
                .into_iter()
                .map(|(k, v)| (k.into(), v.to_string()))
                .collect(),
            });
        }
        low = high.saturating_add(1);
        start = end;
    }
    Ok(Program {
        source: Some(dir.to_path_buf()),
        regions,
        ..Default::default()
    })
}
