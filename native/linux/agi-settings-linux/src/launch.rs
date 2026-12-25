use std::env;

use thiserror::Error;

use crate::models::{AccentName, SettingsTab};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchOptions {
    pub base_url: String,
    pub tab: Option<SettingsTab>,
    pub theme: String,
    pub accent: AccentName,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LaunchError {
    #[error("missing value for {0}")]
    MissingValue(String),
    #[error("unknown settings tab: {0}")]
    InvalidTab(String),
    #[error("unknown accent: {0}")]
    InvalidAccent(String),
    #[error("unexpected argument: {0}")]
    UnexpectedArgument(String),
}

impl LaunchOptions {
    pub fn parse<I, S>(args: I) -> Result<Self, LaunchError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut base_url = String::from("http://127.0.0.1:64222");
        let mut tab = None;
        let mut theme = String::from("system");
        let mut accent = AccentName::Mizar;
        let mut args = args.into_iter().map(Into::into);

        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--base-url" => base_url = next_value(&mut args, &arg)?,
                "--tab" => {
                    let raw = next_value(&mut args, &arg)?;
                    tab = Some(parse_tab(&raw)?);
                }
                "--theme" => theme = next_value(&mut args, &arg)?,
                "--accent" => {
                    let raw = next_value(&mut args, &arg)?;
                    accent = AccentName::ALL
                        .into_iter()
                        .find(|item| item.name() == raw)
                        .ok_or(LaunchError::InvalidAccent(raw))?;
                }
                _ => return Err(LaunchError::UnexpectedArgument(arg)),
            }
        }

        Ok(Self {
            base_url,
            tab,
            theme,
            accent,
        })
    }

    pub fn from_env_args() -> Result<(Self, String), LaunchError> {
        let options = Self::parse(env::args().skip(1))?;
        let token = env::var("MIZAR_SETTINGS_TOKEN").unwrap_or_default();
        Ok((options, token))
    }
}

fn next_value<I>(args: &mut I, flag: &str) -> Result<String, LaunchError>
where
    I: Iterator<Item = String>,
{
    args.next()
        .ok_or_else(|| LaunchError::MissingValue(flag.to_string()))
}

fn parse_tab(raw: &str) -> Result<SettingsTab, LaunchError> {
    SettingsTab::ALL
        .into_iter()
        .find(|tab| format!("{tab:?}").eq_ignore_ascii_case(raw))
        .ok_or_else(|| LaunchError::InvalidTab(raw.to_string()))
}

pub fn should_use_native_gui(
    wayland_display: Option<&str>,
    display: Option<&str>,
    force_web: Option<&str>,
) -> bool {
    force_web != Some("1")
        && [wayland_display, display]
            .into_iter()
            .flatten()
            .any(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_options_and_rejects_unknown_tabs() {
        let options = LaunchOptions::parse([
            "--base-url",
            "http://127.0.0.1:65000",
            "--tab",
            "Appearance",
            "--theme",
            "dark",
            "--accent",
            "emerald",
        ])
        .unwrap();
        assert_eq!(options.base_url, "http://127.0.0.1:65000");
        assert_eq!(options.tab, Some(SettingsTab::Appearance));
        assert_eq!(options.theme, "dark");
        assert_eq!(options.accent, AccentName::Emerald);
        assert_eq!(
            LaunchOptions::parse(["--tab", "not-a-tab"]),
            Err(LaunchError::InvalidTab("not-a-tab".into()))
        );
    }

    #[test]
    fn bearer_token_is_not_a_command_line_option() {
        assert_eq!(
            LaunchOptions::parse(["--token", "secret"]),
            Err(LaunchError::UnexpectedArgument("--token".into()))
        );
    }

    #[test]
    fn native_gui_is_disabled_on_headless_or_forced_web_launches() {
        assert!(!should_use_native_gui(None, None, None));
        assert!(!should_use_native_gui(Some(""), Some(""), Some("0")));
        assert!(!should_use_native_gui(Some("wayland-0"), None, Some("1")));
        assert!(should_use_native_gui(Some("wayland-0"), None, None));
        assert!(should_use_native_gui(None, Some(":0"), Some("0")));
    }
}
