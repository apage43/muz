//! English pronunciation: embedded CMUdict with a spelling-rule fallback.
//!
//! Lyric alignment and the prosody gates share these lookups, so the phones sent
//! to a singing backend are the ones the gates verify.

use std::sync::LazyLock;

static LEXICON: LazyLock<Vec<(&str, &str)>> = LazyLock::new(|| {
    // CMUdict, first pronunciation of each word. The redistribution notice is in
    // cmudict.LICENSE.
    include_str!("cmudict.txt")
        .lines()
        .filter_map(|line| line.split_once(' '))
        .collect()
});

pub type WordSyllable = (Vec<String>, String, Vec<String>, u8);

/// Stress digit (`0`, `1`, `2`) carried by an ARPAbet vowel.
pub fn stress(phone: &str) -> Option<u8> {
    match phone.as_bytes().last()? {
        digit @ b'0'..=b'2' => Some(digit - b'0'),
        _ => None,
    }
}

/// Look up the first CMUdict pronunciation, falling back to English spelling rules.
pub fn lookup_word_phones(word: &str) -> Vec<String> {
    let word: String = word
        .chars()
        .filter_map(|ch| match ch {
            'A'..='Z' | 'a'..='z' => Some(ch.to_ascii_lowercase()),
            '\'' | '’' => Some('\''),
            _ => None,
        })
        .collect();
    let word = word.trim_matches('\'');
    if let Some(phones) = dictionary(word) {
        return phones.split_ascii_whitespace().map(str::to_owned).collect();
    }
    if let Some(base) = word.strip_suffix("'s")
        && let Some(phones) = dictionary(base)
    {
        let mut phones: Vec<_> = phones.split_ascii_whitespace().map(str::to_owned).collect();
        let suffix = match phones.last().map(String::as_str) {
            Some("S" | "Z" | "SH" | "ZH" | "CH" | "JH") => &["IH0", "Z"][..],
            Some("P" | "T" | "K" | "F" | "TH") => &["S"],
            _ => &["Z"],
        };
        phones.extend(suffix.iter().map(|phone| (*phone).to_owned()));
        return phones;
    }
    spelling_to_phones(word)
}

fn dictionary(word: &str) -> Option<&'static str> {
    let index = LEXICON.binary_search_by_key(&word, |&(key, _)| key).ok()?;
    Some(LEXICON[index].1)
}

const GRAPHEMES: &[(&str, &[&str])] = &[
    ("tion", &["SH", "AH", "N"]),
    ("sion", &["ZH", "AH", "N"]),
    ("tch", &["CH"]),
    ("dge", &["JH"]),
    ("igh", &["AY"]),
    ("eau", &["OW"]),
    ("air", &["EH", "R"]),
    ("ear", &["IH", "R"]),
    ("sh", &["SH"]),
    ("ch", &["CH"]),
    ("th", &["TH"]),
    ("ph", &["F"]),
    ("ng", &["NG"]),
    ("ck", &["K"]),
    ("qu", &["K", "W"]),
    ("wh", &["W"]),
    ("ee", &["IY"]),
    ("ea", &["IY"]),
    ("ai", &["EY"]),
    ("ay", &["EY"]),
    ("oa", &["OW"]),
    ("ow", &["OW"]),
    ("oo", &["UW"]),
    ("oi", &["OY"]),
    ("oy", &["OY"]),
    ("ou", &["AW"]),
    ("au", &["AO"]),
    ("aw", &["AO"]),
    ("ew", &["UW"]),
    ("ar", &["AA", "R"]),
    ("or", &["AO", "R"]),
    ("er", &["ER"]),
    ("ir", &["ER"]),
    ("ur", &["ER"]),
];

fn spelling_to_phones(word: &str) -> Vec<String> {
    let vowels = |letter: u8| matches!(letter, b'a' | b'e' | b'i' | b'o' | b'u');
    let written = word.as_bytes();
    let silent_e = written.len() >= 3
        && written.ends_with(b"e")
        && !vowels(written[written.len() - 2])
        && written[..written.len() - 2].iter().copied().any(vowels)
        && !word.ends_with("le");
    let spelling = if silent_e {
        &word[..word.len() - 1]
    } else {
        word
    };
    let mut phones = Vec::with_capacity(spelling.len());
    let mut position = 0;
    while position < spelling.len() {
        let rest = &spelling[position..];
        let letter = rest.as_bytes()[0];
        let next = rest.as_bytes().get(1).copied();
        if position == 0 && matches!(rest.get(..2), Some("kn" | "wr" | "gn" | "ps")) {
            position += 1;
            continue;
        }
        if rest == "le" && position > 0 && !vowels(written[position - 1]) {
            phones.extend(["AH", "L"]);
            break;
        }
        if let Some((letters, symbols)) = GRAPHEMES
            .iter()
            .find(|(letters, _)| rest.starts_with(letters))
        {
            phones.extend_from_slice(symbols);
            position += letters.len();
            continue;
        }
        let long = silent_e && rest.len() == 2;
        let soft = matches!(written.get(position + 1), Some(b'e' | b'i' | b'y'));
        let phone = match letter {
            b'a' if long => "EY",
            b'e' if long => "IY",
            b'i' if long => "AY",
            b'o' if long => "OW",
            b'u' if long => "UW",
            b'a' => "AE",
            b'e' => "EH",
            b'i' => "IH",
            b'o' => "AA",
            b'u' => "AH",
            b'y' if position == 0 => "Y",
            b'y' if next.is_none() => "IY",
            b'y' => "IH",
            b'b' => "B",
            b'c' if soft => "S",
            b'c' | b'k' | b'q' => "K",
            b'd' => "D",
            b'f' => "F",
            b'g' if soft => "JH",
            b'g' => "G",
            b'h' => "HH",
            b'j' => "JH",
            b'l' => "L",
            b'm' => "M",
            b'n' => "N",
            b'p' => "P",
            b'r' => "R",
            b's' => "S",
            b't' => "T",
            b'v' => "V",
            b'w' => "W",
            b'x' if position == 0 => "Z",
            b'x' => {
                phones.push("K");
                "S"
            }
            b'z' => "Z",
            _ => {
                position += 1;
                continue;
            }
        };
        phones.push(phone);
        position += if next == Some(letter) && !vowels(letter) {
            2
        } else {
            1
        };
    }

    let is_vowel = |phone: &&str| {
        matches!(
            *phone,
            "AA" | "AE"
                | "AH"
                | "AO"
                | "AW"
                | "AY"
                | "EH"
                | "ER"
                | "EY"
                | "IH"
                | "IY"
                | "OW"
                | "OY"
                | "UH"
                | "UW"
        )
    };
    let mut total = phones.iter().filter(|phone| is_vowel(phone)).count();
    if total == 0 {
        phones.push("AH");
        total = 1;
    }
    let primary = if ["ee", "eer", "ese", "ette", "ique"]
        .iter()
        .any(|s| word.ends_with(s))
    {
        total - 1
    } else if ["ity", "ical", "ify"].iter().any(|s| word.ends_with(s)) {
        total.saturating_sub(3)
    } else if ["tion", "sion", "ic", "ious"]
        .iter()
        .any(|s| word.ends_with(s))
    {
        total.saturating_sub(2)
    } else {
        0
    };

    let mut vowel_index = 0;
    phones
        .into_iter()
        .map(|phone| {
            let mut symbol = phone.to_owned();
            if is_vowel(&phone) {
                let suffix = if vowel_index == primary {
                    '1'
                } else if vowel_index == 0 && primary >= 2 {
                    '2'
                } else {
                    '0'
                };
                vowel_index += 1;
                symbol.push(suffix);
            }
            symbol
        })
        .collect()
}

fn legal_onset(phones: &[String]) -> bool {
    let mut p = phones.iter().map(String::as_str);
    match (p.next(), p.next(), p.next()) {
        (Some("S"), Some("P" | "T" | "K"), Some("R")) => true,
        (Some("S"), Some("P" | "K"), Some("L")) | (Some("S"), Some("K"), Some("W")) => true,
        (Some("P" | "B" | "T" | "D" | "K" | "G" | "F" | "TH" | "SH"), Some("R"), None) => true,
        (Some("P" | "B" | "K" | "G" | "F" | "S"), Some("L"), None) => true,
        (Some("S"), Some("P" | "T" | "K" | "M" | "N" | "W"), None) => true,
        (Some("T" | "D" | "K" | "G" | "TH"), Some("W"), None) => true,
        (Some("P" | "B" | "K" | "G" | "F" | "M" | "HH" | "V" | "Y"), Some("Y"), None) => true,
        (Some(phone), None, None) => phone != "NG",
        _ => false,
    }
}

/// Split phones at the longest permissible English onset between vowel nuclei.
pub fn word_syllables(word: &str) -> Vec<WordSyllable> {
    let phones = lookup_word_phones(word);
    let nuclei: Vec<_> = phones
        .iter()
        .enumerate()
        .filter_map(|(index, phone)| stress(phone).map(|stress| (index, stress)))
        .collect();
    let mut start = 0;
    let mut syllables = Vec::with_capacity(nuclei.len());
    for (i, &(nucleus, stress)) in nuclei.iter().enumerate() {
        let boundary = if let Some(&(next, _)) = nuclei.get(i + 1) {
            (next.saturating_sub(3).max(nucleus + 1)..next)
                .find(|&split| legal_onset(&phones[split..next]))
                .unwrap_or(next)
        } else {
            phones.len()
        };
        syllables.push((
            phones[start..nucleus].to_vec(),
            phones[nucleus].clone(),
            phones[nucleus + 1..boundary].to_vec(),
            stress,
        ));
        start = boundary;
    }
    syllables
}
