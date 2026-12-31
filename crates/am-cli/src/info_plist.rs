//! L'ajout de clés à un Info.plist sans réécrire le reste. Un Info.plist se lit aussi avec `sed`
//! dans des scripts de build (`<key>LSMinimumSystemVersion</key><string>14.0</string>` sur une même
//! ligne) : le réécrire en entier, avec une autre mise en page, casserait ces scripts et noierait la
//! vraie modification dans le diff.

use std::io::Cursor;

/// Le texte de l'Info.plist `text` avec les clés de `wanted` qui lui manquent, à la fin de son
/// dictionnaire et dans sa mise en page. `None` si cela ne suffit pas à obtenir `wanted` (une valeur
/// changée, une clé retirée), ou si le texte n'est pas du XML : l'appelant le réécrit alors.
pub fn add_missing(text: &str, wanted: &plist::Dictionary) -> Option<String> {
    let current = parse(text)?;
    let missing: Vec<(&String, &plist::Value)> = wanted
        .iter()
        .filter(|(key, _)| !current.contains_key(key))
        .collect();

    let end = text.rfind("</dict>")?;
    let line_start = text[..end].rfind('\n').map_or(0, |index| index + 1);
    let closing_alone = text[line_start..end].trim().is_empty();
    let position = if closing_alone { line_start } else { end };

    let first_key = text.find("<key>")?;
    let key_line = text[..first_key].rfind('\n').map_or(0, |index| index + 1);
    let indent = Some(&text[key_line..first_key])
        .filter(|before| before.trim().is_empty())
        .unwrap_or_default();
    // Clé et valeur sur la même ligne, ou la valeur à la ligne.
    let compact = text[first_key..]
        .split_once("</key>")
        .is_some_and(|(_, rest)| rest.trim_start_matches([' ', '\t']).starts_with('<'));

    let mut added = String::new();
    if !closing_alone {
        added.push('\n');
    }
    for (key, value) in missing {
        added.push_str(indent);
        added.push_str(&format!("<key>{}</key>", escape(key)));
        if compact {
            added.push_str(&one_line(value)?);
        } else {
            added.push('\n');
            added.push_str(&several_lines(value, indent)?);
        }
        added.push('\n');
    }
    let result = format!("{}{added}{}", &text[..position], &text[position..]);
    // Relu : c'est la seule preuve que la mise en page a été bien devinée.
    (parse(&result)? == *wanted).then_some(result)
}

fn parse(text: &str) -> Option<plist::Dictionary> {
    if !text.trim_start().starts_with('<') {
        return None;
    }
    plist::Value::from_reader(Cursor::new(text.as_bytes()))
        .ok()?
        .into_dictionary()
}

fn one_line(value: &plist::Value) -> Option<String> {
    match value {
        plist::Value::String(text) => Some(format!("<string>{}</string>", escape(text))),
        plist::Value::Array(items) => {
            let items: Option<String> = items.iter().map(one_line).collect();
            Some(format!("<array>{}</array>", items?))
        }
        _ => None,
    }
}

fn several_lines(value: &plist::Value, indent: &str) -> Option<String> {
    let plist::Value::Array(items) = value else {
        return Some(format!("{indent}{}", one_line(value)?));
    };
    let deeper = format!("{indent}{}", if indent.is_empty() { "\t" } else { indent });
    let mut lines = format!("{indent}<array>\n");
    for item in items {
        lines.push_str(&format!("{deeper}{}\n", one_line(item)?));
    }
    lines.push_str(&format!("{indent}</array>"));
    Some(lines)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMPACT: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleName</key><string>Démo</string>
<key>LSMinimumSystemVersion</key><string>15.0</string>
</dict></plist>
"#;
    const SPREAD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key>
	<string>Démo</string>
</dict>
</plist>
"#;

    fn with_update_keys(text: &str) -> plist::Dictionary {
        let mut info = parse(text).unwrap();
        info.insert("Feed".to_owned(), "https://maj.example.fr/?a=1&b=2".into());
        info.insert(
            "Keys".to_owned(),
            plist::Value::Array(vec!["une+/=".into(), "deux".into()]),
        );
        info
    }

    #[test]
    fn new_keys_follow_the_layout_and_nothing_else_moves() {
        let wanted = with_update_keys(COMPACT);
        let written = add_missing(COMPACT, &wanted).unwrap();
        assert_eq!(
            written,
            COMPACT.replace(
                "</dict></plist>",
                "<key>Feed</key><string>https://maj.example.fr/?a=1&amp;b=2</string>\n<key>Keys</key><array><string>une+/=</string><string>deux</string></array>\n</dict></plist>"
            )
        );
        let wanted = with_update_keys(SPREAD);
        let written = add_missing(SPREAD, &wanted).unwrap();
        assert_eq!(
            written,
            SPREAD.replace(
                "</dict>",
                "\t<key>Feed</key>\n\t<string>https://maj.example.fr/?a=1&amp;b=2</string>\n\t<key>Keys</key>\n\t<array>\n\t\t<string>une+/=</string>\n\t\t<string>deux</string>\n\t</array>\n</dict>"
            )
        );
    }

    #[test]
    fn a_changed_or_removed_value_is_left_to_a_full_rewrite() {
        let mut changed = with_update_keys(SPREAD);
        changed.insert("CFBundleName".to_owned(), "Autre".into());
        assert_eq!(add_missing(SPREAD, &changed), None);
        let mut removed = with_update_keys(SPREAD);
        removed.remove("CFBundleName");
        assert_eq!(add_missing(SPREAD, &removed), None);
        assert_eq!(add_missing("bplist00", &removed), None);
    }
}
