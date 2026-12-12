//! Built-in line icons, drawn in the style of SF Symbols (rounded 1.75px
//! strokes on a 24px grid). They are tinted at render time.

use iced::{
    Color, Element, Length,
    widget::{svg, svg::Handle},
};

macro_rules! glyph {
    ($name:ident, $body:expr) => {
        pub fn $name() -> Handle {
            static BYTES: &[u8] = concat!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="black" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round">"#,
                $body,
                "</svg>"
            )
            .as_bytes();
            Handle::from_memory(BYTES)
        }
    };
}

// A circle, its right half filled: light and dark.
glyph!(
    appearance,
    r#"<circle cx="12" cy="12" r="8.25"/><path d="M12 3.75a8.25 8.25 0 0 1 0 16.5z" fill="black"/>"#
);
glyph!(search, r#"<circle cx="10.5" cy="10.5" r="6.25"/><path d="M15.2 15.2 20 20"/>"#);
glyph!(power, r#"<path d="M12 3.5v8"/><path d="M7.1 6.6a7.5 7.5 0 1 0 9.8 0"/>"#);
glyph!(
    settings,
    r#"<circle cx="12" cy="12" r="3"/><path d="M12 2.75v2.5M12 18.75v2.5M2.75 12h2.5M18.75 12h2.5M5.46 5.46l1.77 1.77M16.77 16.77l1.77 1.77M5.46 18.54l1.77-1.77M16.77 7.23l1.77-1.77"/><circle cx="12" cy="12" r="6.5"/>"#
);
glyph!(
    documents,
    r#"<path d="M6.5 3.5h7l4 4v12a1 1 0 0 1-1 1h-10a1 1 0 0 1-1-1v-15a1 1 0 0 1 1-1z"/><path d="M13.5 3.5v4h4M8.75 12.5h6.5M8.75 16h6.5"/>"#
);
glyph!(
    pictures,
    r#"<rect x="3.5" y="5" width="17" height="14" rx="2.5"/><circle cx="9" cy="10" r="1.6"/><path d="m4 17 5-4.5 3.5 3 3-2.5 4.5 4"/>"#
);
glyph!(close, r#"<path d="M6 6l12 12M18 6 6 18"/>"#);
glyph!(check, r#"<path d="M5 12.5l4.5 4.5L19 7.5"/>"#);
glyph!(plus, r#"<path d="M12 5v14M5 12h14"/>"#);
// Four squares: an app without its own icon.
glyph!(
    apps,
    r#"<rect x="4.5" y="4.5" width="6" height="6" rx="1.5"/><rect x="13.5" y="4.5" width="6" height="6" rx="1.5"/><rect x="4.5" y="13.5" width="6" height="6" rx="1.5"/><rect x="13.5" y="13.5" width="6" height="6" rx="1.5"/>"#
);
// Two desktops, one behind the other: Task View.
glyph!(
    desktops,
    r#"<rect x="3.5" y="7.5" width="13" height="10" rx="2"/><path d="M7.5 7.5V6a1.5 1.5 0 0 1 1.5-1.5h10A1.5 1.5 0 0 1 20.5 6v8a1.5 1.5 0 0 1-1.5 1.5h-2.5"/>"#
);
glyph!(downloads, r#"<path d="M12 4v11M7.5 10.5 12 15l4.5-4.5M5 19.5h14"/>"#);
glyph!(
    lock,
    r#"<rect x="5" y="10.5" width="14" height="10" rx="2.5"/><path d="M8 10.5V8a4 4 0 0 1 8 0v2.5"/>"#
);
glyph!(moon, r#"<path d="M19.5 14.5A7.5 7.5 0 0 1 9.5 4.5a7.5 7.5 0 1 0 10 10z"/>"#);
glyph!(restart, r#"<path d="M19.5 12a7.5 7.5 0 1 1-2.2-5.3"/><path d="M19.5 4.5v4h-4"/>"#);
glyph!(
    logout,
    r#"<path d="M14 4.5H6.5a1 1 0 0 0-1 1v13a1 1 0 0 0 1 1H14"/><path d="M10.5 12H20M16.5 8.5 20 12l-3.5 3.5"/>"#
);

/// The Candle mark on the start button: a blue squircle with a white
/// candle, its flame lit and its wax run down the sides.
pub fn candle_logo() -> Handle {
    static BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32">
  <defs>
    <linearGradient id="g" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0" stop-color="#4aa3ff"/>
      <stop offset="1" stop-color="#0a64e0"/>
    </linearGradient>
  </defs>
  <rect x="1" y="1" width="30" height="30" rx="8.5" fill="url(#g)"/>
  <path fill="white" fill-rule="evenodd" d="M16 3.6C18 6 18.9 7.8 18.9 9.4C18.9 11.1 17.6 12.3 16 12.3C14.4 12.3 13.1 11.1 13.1 9.4C13.1 7.8 14 6 16 3.6ZM16 8C16.7 8.9 17 9.6 17 10.2C17 10.9 16.55 11.3 16 11.3C15.45 11.3 15 10.9 15 10.2C15 9.6 15.3 8.9 16 8Z"/>
  <path fill="white" d="M12 14.6C12 13.9 12.6 13.5 13.4 13.6C14.4 13.8 15.2 13.3 16.2 13.35C17.3 13.4 18.1 13.8 19 13.55C19.7 13.35 20.1 13.9 20 14.6L19.9 18.4C19.9 19.1 19.4 19.3 19.1 18.9L19.1 24.7C19.1 25.7 20 26.3 21.6 26.8L21.6 27.6L10.4 27.6L10.4 26.8C12 26.3 12.9 25.7 12.9 24.7L12.9 17.6C12.9 18 12.6 18.2 12.3 18C12.1 17.9 12 17.6 12 17.3Z"/>
</svg>"##;
    Handle::from_memory(BYTES)
}

/// A tinted glyph of the given size.
pub fn icon<'a, Message: 'a>(handle: Handle, size: f32, color: Color) -> Element<'a, Message> {
    svg(handle)
        .width(Length::Fixed(size))
        .height(Length::Fixed(size))
        .style(move |_, _| svg::Style { color: Some(color) })
        .into()
}

glyph!(bluetooth, r#"<path d="M7 7.5l10 9-5 4.5V3l5 4.5-10 9"/>"#);
glyph!(
    sun,
    r#"<circle cx="12" cy="12" r="4"/><path d="M12 2.5v2M12 19.5v2M2.5 12h2M19.5 12h2M5.3 5.3l1.4 1.4M17.3 17.3l1.4 1.4M5.3 18.7l1.4-1.4M17.3 6.7l1.4-1.4"/>"#
);
glyph!(
    ethernet,
    r#"<rect x="4" y="9" width="16" height="11" rx="2"/><path d="M8 9V6h8v3M8 16v-3M12 16v-3M16 16v-3"/>"#
);

/// Microphone, struck through when muted.
pub fn microphone(muted: bool) -> Handle {
    cached(format!("microphone-{muted}"), || {
        let mut body = String::from(
            r#"<rect x="9" y="3.5" width="6" height="11" rx="3"/><path d="M5.5 11.5a6.5 6.5 0 0 0 13 0M12 18v2.5"/>"#,
        );
        if muted {
            body.push_str(r#"<path d="M4.5 4.5l15 15"/>"#);
        }
        body
    })
}

/// Glyphs whose shape depends on a value, built once per value.
fn cached(key: String, build: impl FnOnce() -> String) -> Handle {
    use std::{collections::HashMap, sync::Mutex};
    static CACHE: Mutex<Option<HashMap<String, Handle>>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap();
    cache
        .get_or_insert_with(HashMap::new)
        .entry(key)
        .or_insert_with(|| {
            let body = build();
            Handle::from_memory(format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="black" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round">{body}</svg>"#
            ).into_bytes())
        })
        .clone()
}

/// Wi-Fi with 0–3 arcs lit (unlit arcs faint); `None` for Wi-Fi off.
pub fn wifi(level: Option<u8>) -> Handle {
    cached(format!("wifi-{level:?}"), || {
        let arcs = ["M2.5 9a14 14 0 0 1 19 0", "M5.5 12.3a9.5 9.5 0 0 1 13 0", "M8.6 15.6a5 5 0 0 1 6.8 0"];
        let lit = level.unwrap_or(0) as usize;
        let mut body = String::new();
        for (i, arc) in arcs.iter().enumerate() {
            // arcs[0] is the outermost: lit when level >= 3.
            let on = level.is_some() && lit >= 3 - i;
            let opacity = if on { 1.0 } else { 0.3 };
            body.push_str(&format!(r#"<path d="{arc}" stroke-opacity="{opacity}"/>"#));
        }
        body.push_str(r#"<circle cx="12" cy="19" r="1.3" fill="black" stroke="none"/>"#);
        if level.is_none() {
            body.push_str(r#"<path d="M4 4l16 16"/>"#);
        }
        body
    })
}

/// Speaker with 0–3 waves; `None` when muted.
pub fn speaker(level: Option<u8>) -> Handle {
    cached(format!("speaker-{level:?}"), || {
        let mut body = String::from(r#"<path d="M4 9.5h3l4.5-4v13l-4.5-4H4z"/>"#);
        match level {
            None => body.push_str(r#"<path d="M15.5 9.5l5 5M20.5 9.5l-5 5"/>"#),
            Some(level) => {
                let waves = ["M15 10a3 3 0 0 1 0 4", "M17 8a6 6 0 0 1 0 8", "M19 6a9 9 0 0 1 0 12"];
                for wave in waves.iter().take(level as usize) {
                    body.push_str(&format!(r#"<path d="{wave}"/>"#));
                }
            }
        }
        body
    })
}

/// Battery filled to `percent`, with a bolt when charging.
pub fn battery(percent: u8, charging: bool) -> Handle {
    let step = (percent.min(100) / 10) * 10;
    cached(format!("battery-{step}-{charging}"), || {
        let width = 13.0 * step as f32 / 100.0;
        let mut body =
            String::from(r#"<rect x="2.5" y="7" width="17" height="10" rx="2.5"/><path d="M21.5 10.5v3"/>"#);
        // Glyphs are tinted as a whole, so the bolt replaces the level
        // rather than being cut out of it.
        if charging {
            body.push_str(r#"<path d="M12 8.5l-2.5 4h3.5l-2 3" stroke-width="1.5"/>"#);
        } else if width > 0.5 {
            body.push_str(&format!(
                r#"<rect x="4.5" y="9" width="{width:.1}" height="6" rx="1" fill="black" stroke="none"/>"#
            ));
        }
        body
    })
}
