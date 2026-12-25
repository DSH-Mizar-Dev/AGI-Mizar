use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreferencesDto {
    pub theme: String,
    pub accent: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShellSettingsDto {
    pub launch_at_login: bool,
    pub show_dock_icon: bool,
    pub tray_menu_only: bool,
    pub available: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShellSettingsPatchDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_at_login: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_dock_icon: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tray_menu_only: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateInfoDto {
    pub current: String,
    pub latest: Option<String>,
    pub available: bool,
    pub installable: bool,
    pub release_url: Option<String>,
    pub error_code: Option<String>,
    pub error: Option<String>,
    pub supported: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AccountDevice {
    pub id: String,
    pub name: String,
    pub model: String,
    pub platform: String,
    pub login_at: i64,
    pub last_seen_at: i64,
    pub current: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AccountUser {
    pub id: String,
    pub username: String,
    pub email: Option<String>,
    pub plan: String,
    pub paid_until: Option<i64>,
    #[serde(default)]
    pub devices: Vec<AccountDevice>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AccountResponse {
    pub user: Option<AccountUser>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeveloperModeResponse {
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RelayStatusResponse {
    #[serde(default)]
    pub connected: bool,
    #[serde(default)]
    pub state: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AccountDesktop {
    pub device_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub platform: String,
    pub online: bool,
    #[serde(default)]
    pub room: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceStatus {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub model: Option<String>,
    pub online: bool,
    #[serde(default)]
    pub live_activity: bool,
    #[serde(default)]
    pub last_seen_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ServerView {
    pub mode: String,
    pub origin: String,
    pub has_pin: bool,
    pub pin_required: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ServerProbeResult {
    pub ok: bool,
    pub relay_version: Option<String>,
    pub protocol: Option<u32>,
    pub pin_required: bool,
    pub pin_ok: Option<bool>,
    pub error: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NarratorPrefs {
    #[serde(default = "default_tier")]
    pub tier: String,
    #[serde(default)]
    pub cloud_endpoint: String,
    #[serde(default)]
    pub cloud_model: String,
    #[serde(default)]
    pub cloud_api_key_set: bool,
}

impl Default for NarratorPrefs {
    fn default() -> Self {
        Self {
            tier: default_tier(),
            cloud_endpoint: String::new(),
            cloud_model: String::new(),
            cloud_api_key_set: false,
        }
    }
}

fn default_tier() -> String {
    "mizarllm".to_string()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelState {
    #[serde(default)]
    pub installed: Vec<Value>,
    pub active: Option<Value>,
    pub previous: Option<Value>,
    #[serde(default)]
    pub runtime: Value,
    pub download: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DatasetState {
    pub enabled: bool,
    #[serde(default)]
    pub policy_version: u32,
    pub since: Option<i64>,
    #[serde(default)]
    pub excluded_projects: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StateSnapshot {
    pub version: String,
    pub platform: String,
    #[serde(default)]
    pub theme: String,
    #[serde(default)]
    pub devices: Vec<DeviceStatus>,
    #[serde(default)]
    pub model: ModelState,
    #[serde(default)]
    pub dataset: DatasetState,
    #[serde(default)]
    pub server: ServerView,
    #[serde(default)]
    pub narrator: NarratorPrefs,
    #[serde(default)]
    pub engines: Vec<Value>,
    #[serde(default)]
    pub sessions: Vec<Value>,
    #[serde(default)]
    pub interactions: Vec<Value>,
    #[serde(default)]
    pub onboarding: Value,
    #[serde(default)]
    pub dsh_plugin: Value,
    #[serde(default)]
    pub tools: Vec<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CommandResponse<T> {
    pub ok: bool,
    pub value: Option<T>,
    pub error: Option<ApiError>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApiError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SettingsTab {
    Account,
    Server,
    Devices,
    Approval,
    Appearance,
    Startup,
    Privacy,
    About,
}

impl SettingsTab {
    pub const ALL: [Self; 8] = [
        Self::Account,
        Self::Server,
        Self::Devices,
        Self::Approval,
        Self::Appearance,
        Self::Startup,
        Self::Privacy,
        Self::About,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Account => "账户",
            Self::Server => "服务器",
            Self::Devices => "设备与连接",
            Self::Approval => "叙事与审批模型",
            Self::Appearance => "外观",
            Self::Startup => "启动与窗口",
            Self::Privacy => "数据与隐私",
            Self::About => "关于",
        }
    }

    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::Account => "管理你的 AGI Mizar 账户与订阅状态",
            Self::Server => "官方服务或自建中继，连接状态实时可见",
            Self::Devices => "在线设备沿着安全连接汇入本机",
            Self::Approval => "长过程汇总成手机上清楚的一句话",
            Self::Appearance => "主题与强调色会同步到所有窗口",
            Self::Startup => "启动方式、托盘与关闭行为各自独立",
            Self::Privacy => "敏感信息留在本机，可排除项目不进入共享",
            Self::About => "版本更新、开发者选项与项目链接",
        }
    }

    pub const fn symbolic_icon(self) -> &'static str {
        match self {
            Self::Account => "avatar-default-symbolic",
            Self::Server => "network-server-symbolic",
            Self::Devices => "computer-symbolic",
            Self::Approval => "applications-science-symbolic",
            Self::Appearance => "preferences-desktop-appearance-symbolic",
            Self::Startup => "preferences-system-symbolic",
            Self::Privacy => "security-high-symbolic",
            Self::About => "help-about-symbolic",
        }
    }

    fn aliases(self) -> &'static [&'static str] {
        match self {
            Self::Account => &[
                "account",
                "账户",
                "登录",
                "sign in",
                "signin",
                "邮箱",
                "subscription",
                "订阅",
            ],
            Self::Server => &[
                "server",
                "服务器",
                "official",
                "官方",
                "self-hosted",
                "自建",
                "relay",
            ],
            Self::Devices => &[
                "devices",
                "device",
                "设备",
                "desktop",
                "桌面端",
                "phone",
                "手机",
                "连接",
                "connection",
            ],
            Self::Approval => &[
                "approval",
                "narrative",
                "叙事",
                "审批",
                "模型",
                "model",
                "mizarllm",
                "lite",
                "cloud",
                "云端",
            ],
            Self::Appearance => &[
                "appearance",
                "外观",
                "theme",
                "主题",
                "accent",
                "浅色",
                "深色",
                "颜色",
            ],
            Self::Startup => &[
                "startup", "启动", "login", "开机", "dock", "tray", "托盘", "窗口",
            ],
            Self::Privacy => &[
                "privacy", "隐私", "data", "数据", "shared", "共享", "exclude", "排除",
            ],
            Self::About => &[
                "about",
                "关于",
                "version",
                "版本",
                "update",
                "更新",
                "developer",
                "开发者",
            ],
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AccentName {
    Mizar,
    Indigo,
    Emerald,
    Coral,
    Graphite,
}

impl AccentName {
    pub const ALL: [Self; 5] = [
        Self::Mizar,
        Self::Indigo,
        Self::Emerald,
        Self::Coral,
        Self::Graphite,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Mizar => "mizar",
            Self::Indigo => "indigo",
            Self::Emerald => "emerald",
            Self::Coral => "coral",
            Self::Graphite => "graphite",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Mizar => "Mizar 蓝",
            Self::Indigo => "靛蓝",
            Self::Emerald => "翡翠绿",
            Self::Coral => "珊瑚红",
            Self::Graphite => "石墨灰",
        }
    }

    pub const fn colors(self) -> (&'static str, &'static str) {
        match self {
            Self::Mizar => ("#0A78AE", "#38BDF8"),
            Self::Indigo => ("#5856D6", "#A5A3FF"),
            Self::Emerald => ("#0F8C6B", "#45D6A7"),
            Self::Coral => ("#DB594D", "#FF9587"),
            Self::Graphite => ("#5C6470", "#C5C9D0"),
        }
    }
}

pub struct SettingsSearch;

impl SettingsSearch {
    pub fn matches(tab: SettingsTab, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        query.is_empty()
            || tab
                .aliases()
                .iter()
                .any(|alias| alias.to_lowercase().contains(&query))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsHistory {
    entries: Vec<SettingsTab>,
    cursor: usize,
}

impl Default for SettingsHistory {
    fn default() -> Self {
        Self::new(SettingsTab::Account)
    }
}

impl SettingsHistory {
    pub fn new(initial: SettingsTab) -> Self {
        Self {
            entries: vec![initial],
            cursor: 0,
        }
    }

    pub fn current(&self) -> SettingsTab {
        self.entries[self.cursor]
    }

    pub fn navigate(&mut self, tab: SettingsTab) {
        if self.current() == tab {
            return;
        }
        self.entries.truncate(self.cursor + 1);
        self.entries.push(tab);
        self.cursor = self.entries.len() - 1;
    }

    pub fn back(&mut self) -> Option<SettingsTab> {
        if self.cursor == 0 {
            return None;
        }
        self.cursor -= 1;
        Some(self.current())
    }

    pub fn forward(&mut self) -> Option<SettingsTab> {
        if self.cursor + 1 >= self.entries.len() {
            return None;
        }
        self.cursor += 1;
        Some(self.current())
    }

    pub fn can_back(&self) -> bool {
        self.cursor > 0
    }

    pub fn can_forward(&self) -> bool {
        self.cursor + 1 < self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_chinese_and_english_aliases() {
        assert!(SettingsSearch::matches(SettingsTab::Server, "self-hosted"));
        assert!(SettingsSearch::matches(SettingsTab::Server, "自建"));
        assert!(SettingsSearch::matches(SettingsTab::Approval, "mizarllm"));
        assert!(SettingsSearch::matches(SettingsTab::Privacy, "排除"));
        assert!(!SettingsSearch::matches(SettingsTab::About, "self-hosted"));
    }

    #[test]
    fn history_supports_back_forward_and_discards_forward_branch() {
        let mut history = SettingsHistory::new(SettingsTab::Account);
        history.navigate(SettingsTab::Server);
        history.navigate(SettingsTab::Devices);
        assert_eq!(history.back(), Some(SettingsTab::Server));
        assert_eq!(history.forward(), Some(SettingsTab::Devices));
        history.back();
        history.navigate(SettingsTab::Privacy);
        assert!(!history.can_forward());
        assert_eq!(history.current(), SettingsTab::Privacy);
    }

    #[test]
    fn accent_tokens_match_shared_palette() {
        assert_eq!(AccentName::Mizar.colors(), ("#0A78AE", "#38BDF8"));
        assert_eq!(AccentName::Indigo.colors(), ("#5856D6", "#A5A3FF"));
        assert_eq!(AccentName::Emerald.colors(), ("#0F8C6B", "#45D6A7"));
        assert_eq!(AccentName::Coral.colors(), ("#DB594D", "#FF9587"));
        assert_eq!(AccentName::Graphite.colors(), ("#5C6470", "#C5C9D0"));
    }

    #[test]
    fn contract_dtos_round_trip_camel_case_and_shell_snake_case() {
        let state = StateSnapshot {
            version: "0.3.2".into(),
            platform: "linux".into(),
            theme: "dark".into(),
            devices: vec![DeviceStatus {
                id: "phone".into(),
                name: "Phone".into(),
                model: Some("iPhone".into()),
                online: true,
                live_activity: true,
                last_seen_ms: 42,
            }],
            model: ModelState::default(),
            dataset: DatasetState {
                enabled: true,
                policy_version: 1,
                since: Some(12),
                excluded_projects: vec!["private".into()],
            },
            server: ServerView {
                mode: "selfHosted".into(),
                origin: "https://relay.example".into(),
                has_pin: true,
                pin_required: Some(true),
            },
            narrator: NarratorPrefs::default(),
            engines: vec![],
            sessions: vec![],
            interactions: vec![],
            onboarding: Value::Null,
            dsh_plugin: Value::Null,
            tools: vec![],
        };
        let value = serde_json::to_value(&state).unwrap();
        assert_eq!(value["devices"][0]["liveActivity"], true);
        assert_eq!(value["dataset"]["excludedProjects"][0], "private");
        assert_eq!(
            serde_json::from_value::<StateSnapshot>(value).unwrap(),
            state
        );

        let shell = ShellSettingsDto {
            launch_at_login: true,
            show_dock_icon: false,
            tray_menu_only: true,
            available: true,
        };
        let shell_json = serde_json::to_value(&shell).unwrap();
        assert_eq!(shell_json["launch_at_login"], true);
        assert_eq!(
            serde_json::from_value::<ShellSettingsDto>(shell_json).unwrap(),
            shell
        );
    }

    #[test]
    fn response_account_and_probe_dtos_round_trip() {
        let response = CommandResponse {
            ok: true,
            value: Some(AccountUser {
                id: "u1".into(),
                username: "mizar".into(),
                email: Some("a@example.test".into()),
                plan: "free".into(),
                paid_until: None,
                devices: vec![AccountDevice {
                    id: "d1".into(),
                    name: "Desktop".into(),
                    model: "PC".into(),
                    platform: "linux".into(),
                    login_at: 1,
                    last_seen_at: 2,
                    current: true,
                }],
            }),
            error: None,
        };
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["value"]["devices"][0]["lastSeenAt"], 2);
        assert_eq!(
            serde_json::from_value::<CommandResponse<AccountUser>>(json).unwrap(),
            response
        );

        let probe = ServerProbeResult {
            ok: true,
            relay_version: Some("1.0".into()),
            protocol: Some(1),
            pin_required: false,
            pin_ok: None,
            error: None,
            message: None,
        };
        assert_eq!(
            serde_json::from_value::<ServerProbeResult>(serde_json::to_value(&probe).unwrap())
                .unwrap(),
            probe
        );

        let dev = DeveloperModeResponse { enabled: true };
        assert_eq!(
            serde_json::from_value::<DeveloperModeResponse>(serde_json::to_value(&dev).unwrap())
                .unwrap(),
            dev
        );
        let relay = RelayStatusResponse {
            connected: true,
            state: Some("connected".into()),
        };
        assert_eq!(
            serde_json::from_value::<RelayStatusResponse>(serde_json::to_value(&relay).unwrap())
                .unwrap(),
            relay
        );
        assert_eq!(
            SettingsTab::Approval.symbolic_icon(),
            "applications-science-symbolic"
        );
        assert_eq!(AccentName::Mizar.display_name(), "Mizar 蓝");
    }
}
