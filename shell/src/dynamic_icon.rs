//! App icons that show something live, the way a phone's calendar icon
//! shows today's date.
//!
//! An SVG icon opts in by marking `<text>` elements with
//! `data-candle-date="…"`: `day` (day of the month, `11`), `weekday`
//! (`FRI`) or `month` (`DEC`). The shell fills them in when it loads the
//! icon and again when the date changes. Everything else that shows the
//! icon (other desktops, file managers) draws the text as written, so the
//! file stays a valid icon on its own.

/// The attribute that marks a text element to fill in.
const MARKER: &str = "data-candle-date=\"";

/// Whether an SVG has anything to fill in.
pub fn is_dynamic(svg: &str) -> bool {
    svg.contains(MARKER)
}

/// The values for today: (`day`, `weekday`, `month`).
pub fn today() -> [(&'static str, String); 3] {
    use chrono::{Datelike, Local};
    let now = Local::now();
    [
        ("day", now.day().to_string()),
        ("weekday", now.format("%a").to_string().to_uppercase()),
        ("month", now.format("%b").to_string().to_uppercase()),
    ]
}

/// The SVG with every marked text element's content replaced by its value.
/// Elements naming a value that isn't given are left as they are.
pub fn render(svg: &str, values: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(svg.len());
    let mut rest = svg;
    while let Some(at) = rest.find(MARKER) {
        let after_marker = &rest[at + MARKER.len()..];
        let Some(name_end) = after_marker.find('"') else { break };
        let name = &after_marker[..name_end];
        // The element's content: from the end of its start tag to `</text>`.
        let Some(tag_end) = after_marker.find('>') else { break };
        let content = &after_marker[tag_end + 1..];
        let Some(content_end) = content.find("</text>") else { break };
        let Some((_, value)) = values.iter().find(|(key, _)| *key == name) else {
            out.push_str(&rest[..at + MARKER.len()]);
            rest = after_marker;
            continue;
        };
        let start_tag_len = at + MARKER.len() + tag_end + 1;
        out.push_str(&rest[..start_tag_len]);
        out.push_str(&escape(value));
        rest = &content[content_end..];
    }
    out.push_str(rest);
    out
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    const ICON: &str = r#"<svg><rect/><text x="1" data-candle-date="weekday" y="2">MON</text><text data-candle-date="day">1</text><text>keep</text></svg>"#;

    #[test]
    fn fills_in_marked_text() {
        let values = [("day", "25".to_owned()), ("weekday", "FRI".to_owned())];
        assert_eq!(
            render(ICON, &values),
            r#"<svg><rect/><text x="1" data-candle-date="weekday" y="2">FRI</text><text data-candle-date="day">25</text><text>keep</text></svg>"#
        );
    }

    #[test]
    fn leaves_unknown_names_and_plain_svgs_alone() {
        assert_eq!(render(ICON, &[("month", "DEC".to_owned())]), ICON);
        assert_eq!(
            render("<svg><text>x</text></svg>", &[("day", "3".to_owned())]),
            "<svg><text>x</text></svg>"
        );
        assert!(is_dynamic(ICON));
        assert!(!is_dynamic("<svg/>"));
    }
}
