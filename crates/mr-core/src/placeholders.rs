#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    Missing {
        names: Vec<String>,
    },
    UnusableValue {
        name: String,
        reason: &'static str,
    },
}

impl Problem {
    pub fn message(&self) -> String {
        match self {
            Self::Missing { names } => {
                let names = names
                    .iter()
                    .map(|name| format!("{{{name}}}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "the endpoint needs {names}, which this account does not supply; set the \
                     account's placeholders to a URL-safe value"
                )
            }
            Self::UnusableValue { name, reason } => {
                format!("the value for {{{name}}} is unusable: {reason}")
            }
        }
    }
}

const MAX_NAME_LEN: usize = 64;

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    match bytes.next() {
        Some(first) if first.is_ascii_alphabetic() || first == b'_' => {}
        _ => return false,
    }
    bytes.all(is_name_byte)
}

fn is_url_safe(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~'))
}

pub fn names(template: &str) -> Vec<String> {
    let bytes = template.as_bytes();
    let mut found: Vec<String> = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'{' {
            index += 1;
            continue;
        }
        let start = index + 1;
        let mut end = start;
        while end < bytes.len() && end - start < MAX_NAME_LEN && is_name_byte(bytes[end]) {
            end += 1;
        }
        if end > start && end < bytes.len() && bytes[end] == b'}' {
            let name = &template[start..end];
            if is_name(name) && !found.iter().any(|seen| seen == name) {
                found.push(name.to_owned());
            }
            index = end + 1;
        } else {
            index += 1;
        }
    }
    found
}

pub fn substitute<S: std::borrow::Borrow<str>>(
    template: &str,
    values: &std::collections::BTreeMap<String, S>,
) -> Result<String, Problem> {
    let names = names(template);
    if names.is_empty() {
        return Ok(template.to_owned());
    }
    let missing: Vec<String> = names
        .iter()
        .filter(|name| !values.contains_key(name.as_str()))
        .cloned()
        .collect();
    if !missing.is_empty() {
        return Err(Problem::Missing { names: missing });
    }
    let mut out = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'{' {
            let start = index + 1;
            let mut end = start;
            while end < bytes.len() && end - start < MAX_NAME_LEN && is_name_byte(bytes[end]) {
                end += 1;
            }
            if end > start && end < bytes.len() && bytes[end] == b'}' {
                let name = &template[start..end];
                if is_name(name) {
                    let value: &str = values[name].borrow();
                    if !is_url_safe(value) {
                        return Err(Problem::UnusableValue {
                            name: name.to_owned(),
                            reason: "a URL component may only contain letters, digits, '-', '.', \
                                     '_' and '~'",
                        });
                    }
                    out.push_str(value);
                    index = end + 1;
                    continue;
                }
            }
        }
        let ch = template[index..].chars().next().unwrap_or('\u{fffd}');
        out.push(ch);
        index += ch.len_utf8();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn non_ascii_template_text_survives_substitution() {
        let values = BTreeMap::from([("account_id".to_owned(), "abc")]);
        assert_eq!(
            substitute("https://exämple.test/{account_id}/é", &values).unwrap(),
            "https://exämple.test/abc/é"
        );
    }

    #[test]
    fn dot_segments_are_not_usable_values() {
        for value in [".", ".."] {
            let values = BTreeMap::from([("account_id".to_owned(), value)]);
            assert!(substitute("https://h.test/a/{account_id}/b", &values).is_err());
        }
    }
}
