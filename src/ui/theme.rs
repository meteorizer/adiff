use gpui::{Hsla, Pixels, WindowAppearance, px, rgb, rgba};

pub const FONT_SIZE: Pixels = px(13.);
pub const LINE_HEIGHT: Pixels = px(20.);
pub const UI_FONT_SIZE: Pixels = px(12.);

#[cfg(target_os = "windows")]
pub const MONO: &str = "Consolas";
#[cfg(target_os = "macos")]
pub const MONO: &str = "Menlo";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub const MONO: &str = "DejaVu Sans Mono";

#[derive(Clone, Copy)]
pub struct Theme {
    pub background: Hsla,
    pub chrome: Hsla,
    pub border: Hsla,
    pub text: Hsla,
    pub muted: Hsla,
    pub faint: Hsla,
    pub accent: Hsla,
    pub hover: Hsla,
    pub selection: Hsla,
    pub active_line: Hsla,
    pub thumb: Hsla,
    pub hatch: Hsla,
    pub warning: Hsla,
    /// Row background, changed words and overview mark; left and right side.
    pub row: [Hsla; 2],
    pub word: [Hsla; 2],
    pub mark: [Hsla; 2],
    pub changed: Hsla,
}

impl Theme {
    pub fn of(appearance: WindowAppearance) -> Theme {
        match appearance {
            WindowAppearance::Dark | WindowAppearance::VibrantDark => Theme::dark(),
            _ => Theme::light(),
        }
    }

    fn dark() -> Theme {
        Theme {
            background: rgb(0x0E0F12).into(),
            chrome: rgb(0x15171B).into(),
            border: rgb(0x26292F).into(),
            text: rgb(0xD6D9DF).into(),
            muted: rgb(0x8A909C).into(),
            faint: rgb(0x4C525D).into(),
            accent: rgb(0x5B9DFF).into(),
            hover: rgba(0xFFFFFF12).into(),
            selection: rgba(0x5B9DFF4D).into(),
            active_line: rgba(0xFFFFFF0A).into(),
            thumb: rgba(0xFFFFFF26).into(),
            hatch: rgba(0xFFFFFF10).into(),
            warning: rgb(0xE5B454).into(),
            row: [rgba(0xF8514924).into(), rgba(0x3FB95022).into()],
            word: [rgba(0xF851495E).into(), rgba(0x3FB95052).into()],
            mark: [rgb(0xE5534B).into(), rgb(0x46A758).into()],
            changed: rgb(0xD29922).into(),
        }
    }

    fn light() -> Theme {
        Theme {
            background: rgb(0xFFFFFF).into(),
            chrome: rgb(0xF5F6F8).into(),
            border: rgb(0xDADDE3).into(),
            text: rgb(0x1C2026).into(),
            muted: rgb(0x606773).into(),
            faint: rgb(0xA6ACB7).into(),
            accent: rgb(0x1F6FEB).into(),
            hover: rgba(0x00000010).into(),
            selection: rgba(0x1F6FEB38).into(),
            active_line: rgba(0x00000008).into(),
            thumb: rgba(0x00000030).into(),
            hatch: rgba(0x00000012).into(),
            warning: rgb(0x9A6700).into(),
            row: [rgba(0xFF818226).into(), rgba(0x4AC26B26).into()],
            word: [rgba(0xFF818270).into(), rgba(0x4AC26B70).into()],
            mark: [rgb(0xE5534B).into(), rgb(0x46A758).into()],
            changed: rgb(0xD29922).into(),
        }
    }
}
