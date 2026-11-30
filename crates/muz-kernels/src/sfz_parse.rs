use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) enum LoopMode {
    #[default]
    None,
    Continuous,
    Sustain,
    OneShot,
}
#[derive(Clone)]
pub(super) struct Region {
    pub path: PathBuf,
    pub sample: usize,
    pub low: u8,
    pub high: u8,
    pub root: u8,
    pub lovel: u8,
    pub hivel: u8,
    pub lorand: f32,
    pub hirand: f32,
    pub length: u32,
    pub position: u32,
    pub release_trigger: bool,
    pub group: u32,
    pub off_by: u32,
    pub gain: f32,
    pub pan: f32,
    pub tune: f32,
    pub transpose: f32,
    pub offset: usize,
    pub end: usize,
    pub looping: LoopMode,
    pub loop_start: usize,
    pub loop_end: usize,
    pub attack: f32,
    pub decay: f32,
    pub sustain: f32,
    pub release: f32,
}
impl Default for Region {
    fn default() -> Self {
        Self {
            path: Default::default(),
            sample: 0,
            low: 0,
            high: 127,
            root: 60,
            lovel: 0,
            hivel: 127,
            lorand: 0.,
            hirand: 1.,
            length: 1,
            position: 1,
            release_trigger: false,
            group: 0,
            off_by: 0,
            gain: 1.,
            pan: 0.,
            tune: 0.,
            transpose: 0.,
            offset: 0,
            end: usize::MAX,
            looping: LoopMode::None,
            loop_start: 0,
            loop_end: usize::MAX,
            attack: 0.,
            decay: 0.,
            sustain: 1.,
            release: 0.001,
        }
    }
}
pub(super) fn key(s: &str) -> Option<u8> {
    if let Ok(n) = s.parse::<u8>() {
        return (n < 128).then_some(n);
    }
    let mut chars = s.chars();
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
impl Region {
    fn apply(&mut self, k: &str, v: &str, base: &Path) -> io::Result<()> {
        macro_rules! num {
            () => {
                v.parse().map_err(|_| invalid())?
            };
        }
        match k {
            "sample" => self.path = base.join(v.trim_matches('"').replace('\\', "/")),
            "key" => {
                self.root = key(v).ok_or_else(invalid)?;
                self.low = self.root;
                self.high = self.root;
            }
            "lokey" => self.low = key(v).ok_or_else(invalid)?,
            "hikey" => self.high = key(v).ok_or_else(invalid)?,
            "pitch_keycenter" => self.root = key(v).ok_or_else(invalid)?,
            "lovel" => self.lovel = num!(),
            "hivel" => self.hivel = num!(),
            "lorand" => self.lorand = num!(),
            "hirand" => self.hirand = num!(),
            "seq_length" => self.length = v.parse::<u32>().map_err(|_| invalid())?.max(1),
            "seq_position" => self.position = num!(),
            "trigger" => self.release_trigger = v == "release",
            "group" => self.group = num!(),
            "off_by" => self.off_by = num!(),
            "volume" => self.gain = crate::processor::db_gain(num!()),
            "pan" => self.pan = (v.parse::<f32>().map_err(|_| invalid())? * 0.01).clamp(-1., 1.),
            "tune" => self.tune = num!(),
            "transpose" => self.transpose = num!(),
            "offset" => self.offset = num!(),
            "end" => self.end = num!(),
            "loop_start" => self.loop_start = num!(),
            "loop_end" => self.loop_end = num!(),
            "loop_mode" => {
                self.looping = match v {
                    "loop_continuous" => LoopMode::Continuous,
                    "loop_sustain" => LoopMode::Sustain,
                    "one_shot" => LoopMode::OneShot,
                    _ => LoopMode::None,
                }
            }
            "ampeg_attack" => self.attack = num!(),
            "ampeg_decay" => self.decay = num!(),
            "ampeg_sustain" => {
                self.sustain = (v.parse::<f32>().map_err(|_| invalid())? * 0.01).clamp(0., 1.)
            }
            "ampeg_release" => self.release = num!(),
            _ => {}
        }
        Ok(())
    }
}
fn expand(s: &str, defs: &HashMap<String, String>) -> String {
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
        out.push_str(defs.get(name).map_or(name, String::as_str));
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}
pub(super) fn parse(src: &str, dir: &Path) -> io::Result<Vec<Region>> {
    let mut defs = HashMap::new();
    let mut words = Vec::<(String, String)>::new();
    for line in src.lines() {
        let line = line.split("//").next().unwrap_or("").trim();
        if let Some(def) = line
            .strip_prefix("#define")
            .filter(|rest| rest.starts_with(char::is_whitespace))
        {
            let (k, v) = def
                .trim()
                .split_once(char::is_whitespace)
                .ok_or_else(invalid)?;
            defs.insert(k.into(), expand(v.trim(), &defs));
            continue;
        }
        for token in expand(line, &defs)
            .replace('<', " <")
            .replace('>', "> ")
            .split_whitespace()
        {
            if token.starts_with('<') {
                words.push((token.to_owned(), String::new()))
            } else if let Some((k, v)) = token.split_once('=') {
                words.push((k.into(), v.into()))
            } else if let Some((_, v)) = words.last_mut() {
                v.push(' ');
                v.push_str(token);
            }
        }
    }
    let mut levels: [Region; 4] = std::array::from_fn(|_| Region::default());
    let mut level = None;
    let mut base = dir.to_owned();
    let mut regions = Vec::new();
    for (k, v) in words {
        if k.starts_with('<') {
            if level == Some(3) {
                regions.push(levels[3].clone())
            }
            level = match k.as_str() {
                "<global>" => Some(0),
                "<master>" => Some(1),
                "<group>" => Some(2),
                "<region>" => Some(3),
                _ => None,
            };
            if let Some(n) = level {
                levels[n] = if n == 0 {
                    Region::default()
                } else {
                    levels[n - 1].clone()
                };
                for j in n + 1..4 {
                    levels[j] = levels[n].clone();
                }
            }
        } else if let Some(n) = level {
            levels[n].apply(&k, &v, &base)?;
            for j in n + 1..4 {
                levels[j] = levels[n].clone();
            }
        } else if k == "default_path" {
            base = dir.join(v.trim_matches('"').replace('\\', "/"));
        }
    }
    if level == Some(3) {
        regions.push(levels[3].clone())
    }
    Ok(regions)
}

pub(super) fn directory(dir: &Path) -> io::Result<Vec<Region>> {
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
            regions.push(Region {
                path: path.clone(),
                root,
                low,
                high,
                length: count as u32,
                position: i as u32 + 1,
                ..Default::default()
            });
        }
        low = high.saturating_add(1);
        start = end;
    }
    Ok(regions)
}
