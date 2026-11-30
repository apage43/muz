use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
};

use muz_types::SfzProgramOptions;
use std::collections::{BTreeMap, HashSet};
pub(super) type Opcodes = BTreeMap<String, String>;
#[derive(Clone, Default)]
pub(super) struct SourceRegion {
    pub path: PathBuf,
    pub ops: Opcodes,
    pub group_id: usize,
}
pub(super) struct Program {
    pub regions: Vec<SourceRegion>,
    pub cc: [Option<f32>; 128],
    pub labels: BTreeMap<u8, String>,
    pub curves: BTreeMap<u16, Vec<f32>>,
}
impl Default for Program {
    fn default() -> Self {
        let cc = [None; 128];
        Self {
            regions: vec![],
            cc,
            labels: BTreeMap::new(),
            curves: BTreeMap::new(),
        }
    }
}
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
        out.push_str(defs.get(name).ok_or_else(invalid)?);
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
struct Parser<'a> {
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
}
impl Parser<'_> {
    fn level(&self) -> Option<usize> {
        ["<global>", "<master>", "<group>", "<region>"]
            .iter()
            .position(|s| *s == self.section)
    }
    fn finish(&mut self) -> io::Result<()> {
        if self.section == "<region>" {
            let ops = std::mem::take(&mut self.levels[3]);
            let sample = ops.get("sample").ok_or_else(invalid)?;
            let path = if sample == "*silence" {
                PathBuf::new()
            } else {
                clean_path(&self.base.join(sample.trim_matches('"').replace('\\', "/")))
            };
            if self.program.regions.len() >= 65536 {
                return Err(invalid());
            }
            self.program.regions.push(SourceRegion {
                path,
                ops,
                group_id: self.group_id,
            });
        } else if self.section == "<curve>" {
            let id = self
                .curve
                .remove("curve_index")
                .ok_or_else(invalid)?
                .parse()
                .map_err(|_| invalid())?;
            let mut points = BTreeMap::from([(0usize, 0f32), (127, 1.)]);
            for (k, v) in std::mem::take(&mut self.curve) {
                if let Some(n) = k.strip_prefix('v') {
                    let i = n.parse::<usize>().map_err(|_| invalid())?;
                    let v = v.parse::<f32>().map_err(|_| invalid())?;
                    if i > 127 || !v.is_finite() {
                        return Err(invalid());
                    }
                    points.insert(i, v);
                }
            }
            let mut table = vec![0.; 128];
            let points = points.into_iter().collect::<Vec<_>>();
            for pair in points.windows(2) {
                let ((a, x), (b, y)) = (pair[0], pair[1]);
                for i in a..=b {
                    table[i] = x + (y - x) * (i - a) as f32 / (b - a) as f32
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
            return Err(invalid());
        }
        let text = match self.overlay(&p) {
            Some(src) => src.clone(),
            None => std::fs::read_to_string(&p)?,
        };
        self.source(&text, p.parent().unwrap_or(self.root))?;
        self.stack.remove(&identity);
        Ok(())
    }
    fn source(&mut self, src: &str, dir: &Path) -> io::Result<()> {
        self.bytes = self
            .bytes
            .checked_add(src.len())
            .filter(|n| *n <= 64 * 1024 * 1024)
            .ok_or_else(invalid)?;
        let mut block = false;
        for line in src.trim_start_matches('\u{feff}').lines() {
            let line = strip_comments(line, &mut block);
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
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
                continue;
            }
            let line = expand(line, &self.defs)?;
            if let Some(rest) = line.strip_prefix("#include") {
                let name = rest.trim().trim_matches('"').replace('\\', "/");
                let p = [dir, self.root, &self.base]
                    .map(|d| clean_path(&d.join(&name)))
                    .into_iter()
                    .find(|p| self.overlay(p).is_some() || case_path(p).is_file())
                    .ok_or(io::ErrorKind::NotFound)?;
                self.file(&p)?;
                continue;
            }
            for token in tokenize(&line)? {
                if token.starts_with('<') {
                    self.finish()?;
                    self.section = token.to_ascii_lowercase();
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
                                v.parse::<f32>().map_err(|_| invalid())?.clamp(0., 127.) / 127.,
                            );
                        } else if let Some(n) = k
                            .strip_prefix("set_hdcc")
                            .and_then(|n| n.parse::<usize>().ok())
                            .filter(|i| *i < 128)
                        {
                            self.program.cc[n] =
                                Some(v.parse::<f32>().map_err(|_| invalid())?.clamp(0., 1.));
                        } else if let Some(n) =
                            k.strip_prefix("label_cc").and_then(|n| n.parse().ok())
                        {
                            self.program.labels.insert(n, v.into());
                        }
                    }
                }
            }
        }
        if block {
            return Err(invalid());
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
    let mut p = Parser {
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
    };
    if let Some(path) = path {
        p.file(path)?
    } else {
        p.source(text, root)?
    }
    p.finish()?;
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
                path: path.clone(),
                group_id: start,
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
        regions,
        ..Default::default()
    })
}
