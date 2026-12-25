/// Deterministic text normalization, Indian road/junction abbreviation expansion,
/// multi-road chain splitting, bounded Levenshtein fuzzy matching, and landmark-road
/// phrase extraction. 100% pure Rust, zero LLM dependencies.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpatialRelation {
    Beside,
    Near,
    Behind,
    Opposite,
    Along,
    Past,
}

/// Normalize Indian road, junction, and highway names for deterministic matching.
///
/// Examples:
/// - `"Ashok Ngr Rd No. 1"` -> `"ashok nagar road number 1"`
/// - `"Argora Chwk"` -> `"argora chowk"`
/// - `"NH-33"` -> `"nh33"`
/// - `"Albert Ekka Mr"` -> `"albert ekka more"`
pub fn normalize_road_name(raw: &str) -> String {
    let pre = raw
        .trim()
        .to_lowercase()
        .replace(['’', '\'', '.', ',', '(', ')', '/'], " ")
        .replace('#', " number ");

    let raw_tokens: Vec<&str> = pre
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();

    let mut out: Vec<String> = Vec::with_capacity(raw_tokens.len());
    let mut i = 0usize;
    while i < raw_tokens.len() {
        let tok = raw_tokens[i];
        // Merge highway ref tokens: "nh" + "33" -> "nh33", "sh" + "2" -> "sh2"
        if matches!(tok, "nh" | "sh" | "ah")
            && let Some(&next) = raw_tokens.get(i + 1)
            && next.chars().all(|c| c.is_ascii_digit())
        {
            out.push(format!("{tok}{next}"));
            i += 2;
            continue;
        }

        // Handle glued road+number like "rd1" -> "road", "1" or "no1" -> "number", "1"
        if let Some(rest) = tok.strip_prefix("rd")
            && !rest.is_empty()
            && rest.chars().all(|c| c.is_ascii_digit())
        {
            out.push("road".to_string());
            out.push(rest.to_string());
            i += 1;
            continue;
        }
        if let Some(rest) = tok.strip_prefix("no")
            && !rest.is_empty()
            && rest.chars().all(|c| c.is_ascii_digit())
        {
            out.push("number".to_string());
            out.push(rest.to_string());
            i += 1;
            continue;
        }

        let expanded = match tok {
            "rd" => "road",
            "st" | "str" => "street",
            "ln" => "lane",
            "ave" => "avenue",
            "blvd" => "boulevard",
            "ngr" | "nagr" => "nagar",
            "chk" | "chwk" | "chok" => "chowk",
            "mr" | "mor" => "more",
            "no" | "num" | "nbr" => "number",
            "sec" => "sector",
            "blk" => "block",
            "jcn" | "jn" | "jct" => "junction",
            "flyovr" | "flvr" => "flyover",
            "byp" => "bypass",
            "stn" => "station",
            "hosp" => "hospital",
            "mkt" => "market",
            "clg" => "college",
            "univ" => "university",
            "hwy" => "highway",
            "marg" | "mrg" => "marg",
            other => other,
        };
        out.push(expanded.to_string());
        i += 1;
    }

    out.join(" ")
}

/// Split a single `via_roads` string that contains an explicit chain of roads/junctions
/// (e.g. `"Argora Chowk -> Ashok Nagar Rd 1 -> Hinoo"` or `"Kantatoli then Lalpur"`)
/// into ordered segments without breaking comma-formatted names like `"Ashok Nagar, Road Number 1"`.
pub fn split_via_chain(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    // First split on explicit chain delimiters: `->`, `→`, `=>`, `;`, `|`
    let normalized_delims = trimmed
        .replace("->", "\n")
        .replace('→', "\n")
        .replace("=>", "\n")
        .replace([';', '|'], "\n");

    let mut out = Vec::new();
    for chunk in normalized_delims.split('\n') {
        let c = chunk.trim();
        if c.is_empty() {
            continue;
        }
        // Also split on explicit sequential connectors ` then ` / ` and then ` / ` via `
        let lower = c.to_lowercase();
        if lower.contains(" and then ") {
            for part in split_case_insensitive(c, " and then ") {
                if !part.is_empty() {
                    out.push(part);
                }
            }
        } else if lower.contains(" then ") {
            for part in split_case_insensitive(c, " then ") {
                if !part.is_empty() {
                    out.push(part);
                }
            }
        } else if lower.contains(" and ") {
            // Split `"Kadru Road and Harmu Road"` unless the right side is a pure number/suffix.
            let parts = split_case_insensitive(c, " and ");
            if parts.len() > 1 && parts.iter().all(|p| p.split_whitespace().count() >= 1 && p.len() >= 3) {
                out.extend(parts);
            } else {
                out.push(c.to_string());
            }
        } else {
            out.push(c.to_string());
        }
    }

    out
}

fn split_case_insensitive(input: &str, needle_lower: &str) -> Vec<String> {
    let lower = input.to_lowercase();
    let mut parts = Vec::new();
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find(needle_lower) {
        let end = start + rel;
        let seg = input[start..end].trim();
        if !seg.is_empty() {
            parts.push(seg.to_string());
        }
        start = end + needle_lower.len();
    }
    let tail = input[start..].trim();
    if !tail.is_empty() {
        parts.push(tail.to_string());
    }
    parts
}

/// Extract an explicit road/lane/sector number token (e.g. `"Road Number 1"` -> `Some("1")`,
/// `"Ashok Nagar Rd 2"` -> `Some("2")`) so differently numbered roads are never confused.
pub fn extract_road_number(text: &str) -> Option<String> {
    let norm = normalize_road_name(text);
    let tokens: Vec<&str> = norm.split_whitespace().collect();
    for (idx, &tok) in tokens.iter().enumerate() {
        if matches!(
            tok,
            "number" | "road" | "lane" | "sector" | "cross" | "street" | "phase" | "block" | "gate"
        ) && let Some(&next) = tokens.get(idx + 1)
            && next.chars().all(|c| c.is_ascii_digit())
        {
            return Some(next.to_string());
        }
    }
    tokens
        .iter()
        .rev()
        .find(|t| t.len() <= 3 && t.chars().all(|c| c.is_ascii_digit()))
        .map(|s| (*s).to_string())
}

/// Extract a highway reference code like `"nh33"`, `"nh20"`, `"sh2"` from text.
pub fn extract_highway_ref(text: &str) -> Option<String> {
    let norm = normalize_road_name(text);
    for tok in norm.split_whitespace() {
        if (tok.starts_with("nh") || tok.starts_with("sh") || tok.starts_with("ah"))
            && tok.len() >= 3
            && tok[2..].chars().all(|c| c.is_ascii_digit())
        {
            return Some(tok.to_string());
        }
    }
    None
}

/// Detect whether a pass-through query names a junction / roundabout / chowk / crossing.
pub fn is_junction_query(raw: &str) -> bool {
    let norm = normalize_road_name(raw);
    norm.split_whitespace().any(|tok| {
        matches!(
            tok,
            "chowk"
                | "more"
                | "circle"
                | "crossing"
                | "junction"
                | "square"
                | "roundabout"
                | "chauraha"
                | "overbridge"
                | "mod"
                | "gate"
        )
    })
}

/// Detect landmark-anchored relative road phrases such as:
/// - `"the road beside Ashok Nagar Park"` -> `Some((SpatialRelation::Beside, "Ashok Nagar Park"))`
/// - `"lane behind Firayalal"` -> `Some((SpatialRelation::Behind, "Firayalal"))`
/// - `"street opposite St. Xavier's College"` -> `Some((SpatialRelation::Opposite, "St. Xavier's College"))`
/// - `"road next to Capitol Hill"` -> `Some((SpatialRelation::Beside, "Capitol Hill"))`
/// - `"past Firayalal"` -> `Some((SpatialRelation::Past, "Firayalal"))`
pub fn parse_landmark_road_phrase(raw: &str) -> Option<(SpatialRelation, String)> {
    let trimmed = raw.trim();
    let lower = trimmed.to_lowercase();

    const PATTERNS: &[(&str, SpatialRelation)] = &[
        (" in front of ", SpatialRelation::Opposite),
        (" next to ", SpatialRelation::Beside),
        (" right beside ", SpatialRelation::Beside),
        (" right next to ", SpatialRelation::Beside),
        (" beside ", SpatialRelation::Beside),
        (" alongside ", SpatialRelation::Along),
        (" along ", SpatialRelation::Along),
        (" behind ", SpatialRelation::Behind),
        (" opposite to ", SpatialRelation::Opposite),
        (" opposite ", SpatialRelation::Opposite),
        (" near ", SpatialRelation::Near),
        (" past ", SpatialRelation::Past),
        ("in front of ", SpatialRelation::Opposite),
        ("next to ", SpatialRelation::Beside),
        ("beside ", SpatialRelation::Beside),
        ("behind ", SpatialRelation::Behind),
        ("opposite ", SpatialRelation::Opposite),
        ("past ", SpatialRelation::Past),
    ];

    for &(pat, rel) in PATTERNS {
        if let Some(pos) = lower.find(pat) {
            let after = trimmed[pos + pat.len()..].trim();
            let cleaned = after
                .trim_start_matches(|c: char| c == ',' || c == '-' || c.is_whitespace())
                .trim_end_matches(|c: char| c == '.' || c == ',' || c.is_whitespace())
                .trim();
            // Strip leading article "the "
            let anchor = cleaned
                .strip_prefix("the ")
                .or_else(|| cleaned.strip_prefix("The "))
                .unwrap_or(cleaned)
                .trim();
            if anchor.len() >= 3 {
                return Some((rel, anchor.to_string()));
            }
        }
    }

    None
}

/// Bounded Levenshtein edit distance returning `None` if distance exceeds `max_dist`.
pub fn levenshtein_bounded(a: &str, b: &str, max_dist: usize) -> Option<usize> {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let m = a_chars.len();
    let n = b_chars.len();
    if m.abs_diff(n) > max_dist {
        return None;
    }
    if m == 0 {
        return (n <= max_dist).then_some(n);
    }
    if n == 0 {
        return (m <= max_dist).then_some(m);
    }

    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];

    for i in 1..=m {
        curr[0] = i;
        let mut row_min = curr[0];
        for j in 1..=n {
            let cost = usize::from(a_chars[i - 1] != b_chars[j - 1]);
            let v = (prev[j] + 1)
                .min(curr[j - 1] + 1)
                .min(prev[j - 1] + cost);
            curr[j] = v;
            if v < row_min {
                row_min = v;
            }
        }
        if row_min > max_dist {
            return None;
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    let dist = prev[n];
    (dist <= max_dist).then_some(dist)
}

/// Check whether `q_tok` matches any token in `target_tokens` either by exact substring
/// or bounded Levenshtein typo tolerance (`<= 1` for 4–6 chars, `<= 2` for >=7 chars).
/// Pure numeric tokens NEVER fuzzy-match (e.g. `"1"` never matches `"2"`).
pub fn fuzzy_token_matches(q_tok: &str, target_tokens: &[String]) -> bool {
    if q_tok.is_empty() {
        return false;
    }
    let is_numeric = q_tok.chars().all(|c| c.is_ascii_digit());
    let max_dist = if is_numeric {
        0
    } else if q_tok.len() >= 7 {
        2
    } else if q_tok.len() >= 4 {
        1
    } else {
        0
    };

    for t in target_tokens {
        if t == q_tok {
            return true;
        }
        if !is_numeric && t.len() >= 3 && q_tok.len() >= 3 && (t.contains(q_tok) || q_tok.contains(t.as_str())) {
            return true;
        }
        if max_dist > 0
            && !t.chars().all(|c| c.is_ascii_digit())
            && levenshtein_bounded(q_tok, t, max_dist).is_some()
        {
            return true;
        }
    }
    false
}

/// Tokenize a normalized road name into core distinctive tokens (excluding generic street words).
pub fn distinctive_road_tokens(raw: &str) -> Vec<String> {
    let norm = normalize_road_name(raw);
    norm.split_whitespace()
        .filter(|t| {
            !matches!(
                *t,
                "road"
                    | "street"
                    | "lane"
                    | "marg"
                    | "path"
                    | "number"
                    | "avenue"
                    | "boulevard"
                    | "the"
                    | "and"
                    | "via"
                    | "through"
                    | "near"
                    | "from"
                    | "to"
                    | "side"
                    | "way"
            )
        })
        .map(ToString::to_string)
        .collect()
}

pub fn extract_search_tokens(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in raw
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|t| {
            t.len() >= 3
                && !matches!(
                    t.as_str(),
                    "house"
                        | "houses"
                        | "shop"
                        | "shops"
                        | "store"
                        | "stores"
                        | "near"
                        | "nearby"
                        | "place"
                        | "places"
                        | "road"
                        | "street"
                        | "lane"
                        | "marg"
                        | "path"
                        | "number"
                        | "sector"
                        | "block"
                        | "phase"
                        | "main"
                        | "cross"
                        | "the"
                        | "and"
                        | "via"
                )
        })
    {
        if !out.contains(&tok) {
            out.push(tok.clone());
        }
        if tok.len() >= 5 && tok.ends_with('s') && !tok.ends_with("ss") {
            let singular = tok[..tok.len() - 1].to_string();
            if !out.contains(&singular) {
                out.push(singular);
            }
        }
    }
    out
}

/// How well a place's name answers `query`: 0 it is that name, 1 it has every word of it (small
/// typos allowed), 2 anything less. A name may carry a second one in brackets.
pub fn name_rank(name: &str, query: &str) -> u8 {
    let words = |s: &str| {
        s.to_lowercase()
            .replace(['\'', '’', '`'], "")
            .split(|c: char| !(c.is_alphanumeric() || (!c.is_ascii() && !c.is_whitespace())))
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let wanted = words(query);
    if wanted.is_empty() {
        return 2;
    }
    let same = |part: &str| words(part).replace(' ', "") == wanted.replace(' ', "");
    let (outer, inner) = name.split_once('(').unwrap_or((name, ""));
    if same(name) || same(outer) || same(inner) {
        return 0;
    }
    let have = words(name);
    if format!(" {have} ").contains(&format!(" {wanted} "))
        || super::search::misspelt_name(&wanted, &have)
    {
        1
    } else {
        2
    }
}

pub fn corridor_category_synonyms(cat: &str) -> (Vec<String>, Vec<String>) {
    match cat {
        "flower" | "flowers" | "florist" | "florists" | "flower_shop" | "flower shop" => (
            vec!["florist".to_string(), "flower".to_string()],
            vec![
                "flower".to_string(),
                "florist".to_string(),
                "bouquet".to_string(),
            ],
        ),
        "pharmacy"
        | "pharmacies"
        | "medicine"
        | "medicines"
        | "medical"
        | "medical store"
        | "chemist"
        | "drugstore" => (
            vec!["pharmacy".to_string(), "medical_supply".to_string()],
            vec![
                "pharm".to_string(),
                "medic".to_string(),
                "chemist".to_string(),
            ],
        ),
        "fuel" | "petrol" | "gas" | "petrol_pump" | "petrol pump" | "gas_station" => (
            vec!["fuel".to_string()],
            vec![
                "petrol".to_string(),
                "fuel".to_string(),
                "diesel".to_string(),
            ],
        ),
        "supermarket" | "grocery" | "groceries" | "mart" => (
            vec!["supermarket".to_string()],
            vec![
                "supermarket".to_string(),
                "grocery".to_string(),
                "mart".to_string(),
            ],
        ),
        "restaurant" | "food" | "cafe" | "coffee" | "eatery" => (
            vec![
                "food".to_string(),
                "cafe".to_string(),
                "restaurant".to_string(),
            ],
            vec![
                "restaurant".to_string(),
                "food".to_string(),
                "cafe".to_string(),
                "biryani".to_string(),
            ],
        ),
        "atm" | "bank" => (
            vec!["atm".to_string(), "bank".to_string()],
            vec!["bank".to_string(), "atm".to_string()],
        ),
        "hospital" | "clinic" | "doctor" => (
            vec!["hospital".to_string()],
            vec!["hospital".to_string(), "clinic".to_string()],
        ),
        other => (vec![other.to_string()], Vec::new()),
    }
}

#[cfg(test)]
mod name_tests {
    use super::name_rank;

    #[test]
    fn the_name_itself_beats_names_that_share_a_word() {
        assert_eq!(name_rank("Samdariya Mall", "samdariya mall"), 0);
        assert_eq!(name_rank("Geetha’s Store", "Geethas store"), 0);
        assert_eq!(name_rank("渋谷駅 (Shibuya Station)", "shibuya station"), 0);
        assert_eq!(name_rank("New Samdariya Mall", "samdariya mall"), 1);
        assert_eq!(name_rank("appolo pharmcy", "Apollo Pharmacy"), 1);
        assert_eq!(name_rank("Jabalpur Hospital", "Jabalpur Junction"), 2);
        assert_eq!(name_rank("Hazratganj", "Sahara Ganj Mall"), 2);
    }
}
