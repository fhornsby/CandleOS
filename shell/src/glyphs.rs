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

/// The Lindos mark on the start button: a blue squircle with a light
/// "window" whose lower-left corner forms an L.
pub fn lindos_logo() -> Handle {
    static BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32">
  <defs>
    <linearGradient id="g" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0" stop-color="#4aa3ff"/>
      <stop offset="1" stop-color="#0a64e0"/>
    </linearGradient>
  </defs>
  <rect x="1" y="1" width="30" height="30" rx="8.5" fill="url(#g)"/>
  <path d="M10.5 8.5v15h11" fill="none" stroke="white" stroke-width="3.2" stroke-linecap="round" stroke-linejoin="round"/>
  <circle cx="20.5" cy="11.5" r="2.4" fill="white" fill-opacity="0.85"/>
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
