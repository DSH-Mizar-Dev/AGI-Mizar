use crate::models::AccentName;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorScheme {
    Default,
    ForceLight,
    ForceDark,
}

impl ColorScheme {
    pub fn from_theme(theme: &str) -> Self {
        match theme {
            "light" => Self::ForceLight,
            "dark" | "oled" => Self::ForceDark,
            _ => Self::Default,
        }
    }
}

pub fn accent_css(accent: AccentName, dark: bool) -> String {
    let (light, dark_color) = accent.colors();
    let accent = if dark { dark_color } else { light };
    format!(
        "@define-color accent_bg_color {accent};\n\
         @define-color accent_color {accent};\n\
         @define-color accent_fg_color #ffffff;\n\
         * {{ --accent-bg-color: {accent}; --accent-color: {accent}; --accent-fg-color: #ffffff; }}\n\
         button.suggested-action {{ background-color: @accent_bg_color; color: @accent_fg_color; }}\n\
         row:selected {{ border-left: 3px solid @accent_color; }}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn css_emits_both_light_and_dark_accent_tokens() {
        for accent in AccentName::ALL {
            let (light, dark) = accent.colors();
            for (scheme, token) in [(false, light), (true, dark)] {
                let css = accent_css(accent, scheme);
                assert!(css.contains(&format!("@define-color accent_bg_color {token};")));
                assert!(css.contains(&format!("--accent-color: {token}")));
                assert!(css.contains("--accent-fg-color: #ffffff"));
            }
        }
    }

    #[test]
    fn theme_maps_to_adwaita_color_scheme() {
        assert_eq!(ColorScheme::from_theme("system"), ColorScheme::Default);
        assert_eq!(ColorScheme::from_theme("light"), ColorScheme::ForceLight);
        assert_eq!(ColorScheme::from_theme("dark"), ColorScheme::ForceDark);
        assert_eq!(ColorScheme::from_theme("oled"), ColorScheme::ForceDark);
    }
}
