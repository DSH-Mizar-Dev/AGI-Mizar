use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::prelude::*;
use gtk4 as gtk;
use serde_json::{json, Value};

use crate::client::KernelApiClient;
use crate::models::{
    AccentName, AccountResponse, DeveloperModeResponse, RelayStatusResponse, SettingsTab,
    ShellSettingsPatchDto,
};
use crate::theme::{accent_css, ColorScheme};

pub fn build_tab(
    tab: SettingsTab,
    client: KernelApiClient,
    accent_provider: gtk::CssProvider,
) -> gtk::Widget {
    let page = adw::PreferencesPage::new();
    let group = adw::PreferencesGroup::new();
    group.set_title(tab.label());
    group.set_description(Some(tab.subtitle()));
    page.add(&group);
    group.add(&super::demos::hero(tab));

    match tab {
        SettingsTab::Account => account(&group, client),
        SettingsTab::Server => server(&group, client),
        SettingsTab::Devices => devices(&group, client),
        SettingsTab::Approval => approval(&group, client),
        SettingsTab::Appearance => appearance(&group, client, accent_provider),
        SettingsTab::Startup => startup(&group, client),
        SettingsTab::Privacy => privacy(&group, client),
        SettingsTab::About => about(&group, client),
    }
    page.upcast()
}

fn confirm_action<F: FnOnce() + 'static>(
    anchor: &impl IsA<gtk::Widget>,
    title: &str,
    detail: &str,
    confirm_label: &str,
    on_confirm: F,
) {
    let parent = anchor
        .root()
        .and_then(|root| root.downcast::<gtk::Window>().ok());
    let dialog = gtk::AlertDialog::builder()
        .modal(true)
        .message(title)
        .detail(detail)
        .cancel_button(0)
        .default_button(0)
        .build();
    dialog.set_buttons(&["取消", confirm_label]);
    dialog.choose(
        parent.as_ref(),
        None::<&gtk::gio::Cancellable>,
        move |result| {
            if matches!(result, Ok(1)) {
                on_confirm();
            }
        },
    );
}

fn account(group: &adw::PreferencesGroup, client: KernelApiClient) {
    let status_row = adw::ActionRow::new();
    status_row.set_title("当前账户");
    status_row.set_subtitle("正在读取账户状态…");
    group.add(&status_row);

    let refresh_status: Rc<dyn Fn()> = Rc::new({
        let client = client.clone();
        let status_row = status_row.clone();
        move || {
            let status_row = status_row.clone();
            run_async_with(
                client.clone(),
                |client| async move {
                    let response = client
                        .command::<AccountResponse>(&json!({"op": "account"}))
                        .await?;
                    Ok(response.value.and_then(|value| value.user))
                },
                move |result| match result {
                    Ok(Some(user)) => {
                        status_row.set_title(&user.username);
                        let sub = match user.email {
                            Some(email) if !email.is_empty() => format!("{email} · {}", user.plan),
                            _ => format!("计划：{}", user.plan),
                        };
                        status_row.set_subtitle(&sub);
                    }
                    Ok(None) => {
                        status_row.set_title("尚未登录");
                        status_row.set_subtitle("登录后可同步多端设备与云端服务");
                    }
                    Err(error) => {
                        status_row.set_title("账户状态不可用");
                        status_row.set_subtitle(&error);
                    }
                },
            );
        }
    });
    refresh_status();

    let identifier = gtk::Entry::new();
    identifier.set_placeholder_text(Some("邮箱或用户名"));
    let password = gtk::PasswordEntry::new();
    password.set_placeholder_text(Some("密码"));
    add_widget(group, "登录账户", "账户凭据仅发送给本机内核", &identifier);
    add_widget(group, "密码", "", &password);
    add_button(group, "登录", "提交账户登录", {
        let client = client.clone();
        let identifier = identifier.clone();
        let password = password.clone();
        let refresh_status = refresh_status.clone();
        move || {
            let id_text = identifier.text().trim().to_string();
            let pw_text = password.text().to_string();
            let password = password.clone();
            let refresh_status = refresh_status.clone();
            run_async_with(
                client.clone(),
                move |client| async move {
                    let response = client
                        .command::<Value>(&json!({
                            "op": "account_login",
                            "identifier": id_text,
                            "password": pw_text
                        }))
                        .await?;
                    if !response.ok {
                        return Err(std::io::Error::other("account login rejected").into());
                    }
                    Ok(())
                },
                move |result| {
                    if result.is_ok() {
                        password.set_text("");
                        refresh_status();
                    }
                },
            );
        }
    });
    add_button(
        group,
        "退出登录",
        "需要确认后才会清除本机登录状态",
        {
            let group = group.clone();
            let client = client.clone();
            let refresh_status = refresh_status.clone();
            move || {
                let client = client.clone();
                let refresh_status = refresh_status.clone();
                confirm_action(
                    &group,
                    "确定要退出当前账户吗？",
                    "退出后本机将清除登录状态。",
                    "退出登录",
                    move || {
                        run_async_with(
                            client,
                            |client| async move {
                                let response = client
                                    .command::<Value>(&json!({"op": "account_logout"}))
                                    .await?;
                                if !response.ok {
                                    return Err(std::io::Error::other("logout rejected").into());
                                }
                                Ok(())
                            },
                            move |result| {
                                if result.is_ok() {
                                    refresh_status();
                                }
                            },
                        );
                    },
                );
            }
        },
    );
}

fn server(group: &adw::PreferencesGroup, client: KernelApiClient) {
    let status_row = adw::ActionRow::new();
    status_row.set_title("连接模式");
    status_row.set_subtitle("正在读取服务器配置…");
    group.add(&status_row);

    let origin = gtk::Entry::new();
    origin.set_placeholder_text(Some("https://relay.example.com"));
    let pin = gtk::PasswordEntry::new();
    pin.set_placeholder_text(Some("服务器 PIN（留空保留已保存 PIN）"));
    add_widget(group, "自建服务器地址", "输入 HTTPS relay 地址", &origin);
    add_widget(group, "PIN", "留空将保持已保存的 PIN 不变", &pin);

    run_async_with(
        client.clone(),
        |client| async move { Ok(client.state().await?.server) },
        {
            let status_row = status_row.clone();
            let origin = origin.clone();
            let pin = pin.clone();
            move |result| match result {
                Ok(server) => {
                    origin.set_text(&server.origin);
                    if server.has_pin {
                        pin.set_placeholder_text(Some("已配置 PIN（留空保持不变）"));
                    }
                    let mode_label = if server.mode.eq_ignore_ascii_case("selfHosted") {
                        format!("当前：自建服务器（{}）", server.origin)
                    } else {
                        "当前：官方服务器".to_string()
                    };
                    status_row.set_subtitle(&mode_label);
                }
                Err(error) => status_row.set_subtitle(&format!("无法读取配置：{error}")),
            }
        },
    );

    add_button(
        group,
        "检测并切换",
        "先检测 relay，再保存服务器偏好",
        {
            let client = client.clone();
            let origin = origin.clone();
            let pin = pin.clone();
            let status_row = status_row.clone();
            move || {
                let origin_text = origin.text().trim().to_string();
                let pin_text = pin.text().to_string();
                let pin_value: Option<String> = (!pin_text.is_empty()).then_some(pin_text);
                let status_row = status_row.clone();
                let origin_for_label = origin_text.clone();
                run_async_with(
                    client.clone(),
                    move |client| async move {
                        let probe = client
                            .command::<Value>(&json!({
                                "op": "server_probe",
                                "origin": &origin_text,
                                "pin": &pin_value
                            }))
                            .await?;
                        let verified = probe
                            .value
                            .as_ref()
                            .and_then(|value| value.get("ok"))
                            .and_then(Value::as_bool)
                            == Some(true);
                        if !probe.ok || !verified {
                            return Err(std::io::Error::other("relay verification failed").into());
                        }
                        let saved = client
                            .command::<Value>(&json!({
                                "op": "set_server_prefs",
                                "mode": "selfHosted",
                                "origin": &origin_text,
                                "pin": &pin_value
                            }))
                            .await?;
                        if !saved.ok {
                            return Err(
                                std::io::Error::other("saving relay preferences failed").into()
                            );
                        }
                        Ok(())
                    },
                    move |result| match result {
                        Ok(()) => status_row
                            .set_subtitle(&format!("当前：自建服务器（{origin_for_label}）")),
                        Err(error) => status_row.set_subtitle(&format!("检测或切换失败：{error}")),
                    },
                );
            }
        },
    );
    add_button(
        group,
        "使用官方服务器",
        "立即切换到官方服务",
        {
            let client = client.clone();
            let status_row = status_row.clone();
            move || {
                let status_row = status_row.clone();
                run_async_with(
                    client.clone(),
                    |client| async move {
                        let response = client
                            .command::<Value>(&json!({
                                "op": "set_server_prefs",
                                "mode": "official",
                                "origin": "",
                                "pin": ""
                            }))
                            .await?;
                        if !response.ok {
                            return Err(std::io::Error::other("switch to official failed").into());
                        }
                        Ok(())
                    },
                    move |result| match result {
                        Ok(()) => status_row.set_subtitle("当前：官方服务器"),
                        Err(error) => status_row.set_subtitle(&format!("切换失败：{error}")),
                    },
                );
            }
        },
    );
}

fn devices(group: &adw::PreferencesGroup, client: KernelApiClient) {
    let relay_row = adw::ActionRow::new();
    relay_row.set_title("连接状态");
    relay_row.set_subtitle("正在读取本机与 relay 连接…");
    group.add(&relay_row);

    let list_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
    group.add(&list_box);

    let reload_devices: Rc<dyn Fn()> = Rc::new({
        let client = client.clone();
        let relay_row = relay_row.clone();
        let list_box = list_box.clone();
        let group = group.clone();
        move || {
            let relay_row = relay_row.clone();
            let list_box = list_box.clone();
            let client_for_forget = client.clone();
            let group = group.clone();
            run_async_with(
                client.clone(),
                |client| async move {
                    let state = client.state().await?;
                    let relay = client
                        .command::<RelayStatusResponse>(&json!({"op": "relay_status"}))
                        .await
                        .ok()
                        .and_then(|resp| resp.value);
                    Ok((state, relay))
                },
                move |result| {
                    while let Some(child) = list_box.first_child() {
                        list_box.remove(&child);
                    }
                    match result {
                        Ok((state, relay)) => {
                            let connected = relay.as_ref().is_some_and(|r| r.connected);
                            let relay_text = relay.and_then(|r| r.state).unwrap_or_else(|| {
                                if connected {
                                    "隧道在线"
                                } else {
                                    "等待重连"
                                }
                                .to_string()
                            });
                            relay_row.set_subtitle(&format!(
                                "{} · {}",
                                if connected { "已连接" } else { "未连接" },
                                relay_text
                            ));

                            let desktop_row = adw::ActionRow::new();
                            desktop_row.set_title("AGI Mizar 桌面端");
                            desktop_row.set_subtitle(&format!("本机 · {}", state.platform));
                            list_box.append(&desktop_row);

                            for device in state.devices {
                                let row = adw::ActionRow::new();
                                row.set_title(&device.name);
                                row.set_subtitle(if device.online { "在线" } else { "离线" });
                                let forget = gtk::Button::with_label("移除");
                                forget.set_valign(gtk::Align::Center);
                                forget.connect_clicked({
                                    let group = group.clone();
                                    let client = client_for_forget.clone();
                                    let list_box = list_box.clone();
                                    let row = row.clone();
                                    let id = device.id.clone();
                                    let name = device.name.clone();
                                    move |_| {
                                        let client = client.clone();
                                        let list_box = list_box.clone();
                                        let row = row.clone();
                                        let id = id.clone();
                                        confirm_action(
                                            &group,
                                            &format!("确定移除“{name}”吗？"),
                                            "移除后本机将吊销该设备的本地令牌。",
                                            "移除",
                                            move || {
                                                run_async_with(
                                                    client,
                                                    move |client| async move {
                                                        let response = client
                                                            .command::<Value>(&json!({
                                                                "op": "device_forget",
                                                                "id": id
                                                            }))
                                                            .await?;
                                                        if !response.ok {
                                                            return Err(std::io::Error::other(
                                                                "device_forget failed",
                                                            )
                                                            .into());
                                                        }
                                                        Ok(())
                                                    },
                                                    move |res| {
                                                        if res.is_ok() {
                                                            list_box.remove(&row);
                                                        }
                                                    },
                                                );
                                            },
                                        );
                                    }
                                });
                                row.add_suffix(&forget);
                                list_box.append(&row);
                            }
                        }
                        Err(error) => {
                            relay_row.set_subtitle(&format!("读取设备状态失败：{error}"));
                        }
                    }
                },
            );
        }
    });
    reload_devices();

    add_button(
        group,
        "刷新设备",
        "重新读取内核设备与连接状态",
        {
            let reload_devices = reload_devices.clone();
            move || reload_devices()
        },
    );
}

fn approval(group: &adw::PreferencesGroup, client: KernelApiClient) {
    let current_row = adw::ActionRow::new();
    current_row.set_title("当前模型");
    current_row.set_subtitle("正在读取审批模型配置…");
    group.add(&current_row);

    let active_tier = Rc::new(RefCell::new(String::from("mizarllm")));
    for (title, tier) in [
        ("Mizarllm", "mizarllm"),
        ("Mizarllm Lite", "mizarllm_lite"),
        ("云端模型", "cloud"),
    ] {
        let client = client.clone();
        let current_row = current_row.clone();
        let active_tier = active_tier.clone();
        add_button(group, title, "切换叙事与审批模型", move || {
            *active_tier.borrow_mut() = tier.to_string();
            current_row.set_subtitle(&format!("已选择：{title}"));
            command(&client, json!({"op": "set_narrator_prefs", "tier": tier}));
        });
    }

    let endpoint = gtk::Entry::new();
    endpoint.set_placeholder_text(Some("https://api.example.com/v1"));
    let model = gtk::Entry::new();
    model.set_placeholder_text(Some("模型名称"));
    let api_key = gtk::PasswordEntry::new();
    api_key.set_placeholder_text(Some("API key（留空保持不变）"));
    add_widget(group, "云端地址", "", &endpoint);
    add_widget(group, "模型", "", &model);
    let key_row = add_widget(group, "API key", "密钥不会从内核读回", &api_key);

    run_async_with(
        client.clone(),
        |client| async move { Ok(client.state().await?.narrator) },
        {
            let current_row = current_row.clone();
            let active_tier = active_tier.clone();
            let endpoint = endpoint.clone();
            let model = model.clone();
            let key_row = key_row.clone();
            move |result| match result {
                Ok(prefs) => {
                    *active_tier.borrow_mut() = prefs.tier.clone();
                    let label = match prefs.tier.as_str() {
                        "mizarllm_lite" => "Mizarllm Lite",
                        "cloud" => "云端模型",
                        _ => "Mizarllm",
                    };
                    current_row.set_subtitle(&format!("当前：{label}"));
                    endpoint.set_text(&prefs.cloud_endpoint);
                    model.set_text(&prefs.cloud_model);
                    key_row.set_subtitle(if prefs.cloud_api_key_set {
                        "已配置 API key（留空将保持不变）"
                    } else {
                        "尚未配置 API key"
                    });
                }
                Err(error) => current_row.set_subtitle(&format!("无法读取模型配置：{error}")),
            }
        },
    );

    add_button(
        group,
        "保存云端模型",
        "保存 endpoint、model 与可选的新 API key",
        {
            let client = client.clone();
            let endpoint = endpoint.clone();
            let model = model.clone();
            let api_key = api_key.clone();
            let key_row = key_row.clone();
            let current_row = current_row.clone();
            move || {
                let key_text = api_key.text().to_string();
                let key_value: Option<String> = (!key_text.is_empty()).then_some(key_text);
                let mut payload = json!({
                    "op": "set_narrator_prefs",
                    "tier": "cloud",
                    "cloud_endpoint": endpoint.text().trim(),
                    "cloud_model": model.text().trim()
                });
                if let Some(ref key) = key_value {
                    payload["cloud_api_key"] = json!(key);
                }
                command(&client, payload);
                current_row.set_subtitle("当前：云端模型");
                if key_value.is_some() {
                    api_key.set_text("");
                    key_row.set_subtitle("已保存新的 API key");
                }
            }
        },
    );
    add_button(
        group,
        "清除云端密钥",
        "清除已保存的云端模型 API key",
        {
            let group = group.clone();
            let client = client.clone();
            let active_tier = active_tier.clone();
            let key_row = key_row.clone();
            move || {
                let client = client.clone();
                let tier = active_tier.borrow().clone();
                let key_row = key_row.clone();
                confirm_action(
                    &group,
                    "清除 API key",
                    "确定要清除已保存的云端模型密钥吗？",
                    "清除",
                    move || {
                        command(
                            &client,
                            json!({
                                "op": "set_narrator_prefs",
                                "tier": tier,
                                "cloud_api_key": ""
                            }),
                        );
                        key_row.set_subtitle("未配置 API key");
                    },
                );
            }
        },
    );
    add_button(
        group,
        "检查本地模型",
        "检查可用的 Mizarllm 版本",
        {
            let client = client.clone();
            move || command(&client, json!({"op": "model_check"}))
        },
    );
    add_button(
        group,
        "取消下载",
        "中止正在进行的本地模型下载",
        {
            let client = client.clone();
            move || command(&client, json!({"op": "model_cancel"}))
        },
    );
    add_button(group, "回滚模型", "恢复上一个本地模型版本", {
        let client = client.clone();
        move || command(&client, json!({"op": "model_rollback"}))
    });
}

fn appearance(
    group: &adw::PreferencesGroup,
    client: KernelApiClient,
    accent_provider: gtk::CssProvider,
) {
    let style_manager = adw::StyleManager::default();
    let active_accent = Rc::new(Cell::new(AccentName::Mizar));
    let status_row = adw::ActionRow::new();
    status_row.set_title("当前外观");
    status_row.set_subtitle("正在同步偏好…");
    group.add(&status_row);

    run_async_with(
        client.clone(),
        |client| async move { Ok(client.preferences().await?) },
        {
            let active_accent = active_accent.clone();
            let style_manager = style_manager.clone();
            let accent_provider = accent_provider.clone();
            let status_row = status_row.clone();
            move |result| {
                if let Ok(prefs) = result {
                    style_manager.set_color_scheme(match ColorScheme::from_theme(&prefs.theme) {
                        ColorScheme::Default => adw::ColorScheme::Default,
                        ColorScheme::ForceLight => adw::ColorScheme::ForceLight,
                        ColorScheme::ForceDark => adw::ColorScheme::ForceDark,
                    });
                    let accent = AccentName::ALL
                        .into_iter()
                        .find(|item| item.name().eq_ignore_ascii_case(&prefs.accent))
                        .unwrap_or(AccentName::Mizar);
                    active_accent.set(accent);
                    accent_provider.load_from_string(&accent_css(accent, style_manager.is_dark()));
                    status_row.set_subtitle(&format!(
                        "主题：{} · 强调色：{}",
                        prefs.theme,
                        accent.display_name()
                    ));
                }
            }
        },
    );

    for (label, theme) in [("跟随系统", "system"), ("浅色", "light"), ("深色", "dark")] {
        let client = client.clone();
        let provider = accent_provider.clone();
        let style_manager = style_manager.clone();
        let active_accent = active_accent.clone();
        let status_row = status_row.clone();
        add_button(
            group,
            label,
            "立即应用主题到所有窗口",
            move || {
                style_manager.set_color_scheme(match ColorScheme::from_theme(theme) {
                    ColorScheme::Default => adw::ColorScheme::Default,
                    ColorScheme::ForceLight => adw::ColorScheme::ForceLight,
                    ColorScheme::ForceDark => adw::ColorScheme::ForceDark,
                });
                let accent = active_accent.get();
                provider.load_from_string(&accent_css(accent, style_manager.is_dark()));
                status_row.set_subtitle(&format!(
                    "主题：{label} · 强调色：{}",
                    accent.display_name()
                ));
                command(&client, json!({"op": "set_theme", "theme": theme}));
            },
        );
    }
    for accent in AccentName::ALL {
        let client = client.clone();
        let provider = accent_provider.clone();
        let style_manager = style_manager.clone();
        let active_accent = active_accent.clone();
        let status_row = status_row.clone();
        add_button(
            group,
            accent.display_name(),
            "实时应用强调色",
            move || {
                active_accent.set(accent);
                provider.load_from_string(&accent_css(accent, style_manager.is_dark()));
                status_row.set_subtitle(&format!("当前强调色：{}", accent.display_name()));
                command(
                    &client,
                    json!({"op": "set_accent", "accent": accent.name()}),
                );
            },
        );
    }
}

fn startup(group: &adw::PreferencesGroup, client: KernelApiClient) {
    add_switch(group, "开机静默启动", "launch_at_login", client.clone());
    add_switch(group, "在任务栏显示图标", "show_dock_icon", client.clone());
    add_switch(group, "点击托盘只打开快捷菜单", "tray_menu_only", client);
}

fn privacy(group: &adw::PreferencesGroup, client: KernelApiClient) {
    let sharing = gtk::Switch::new();
    sharing.set_valign(gtk::Align::Center);
    let loading = Rc::new(Cell::new(true));
    let excluded = Rc::new(RefCell::new(Vec::<String>::new()));

    let row = adw::ActionRow::new();
    row.set_title("匿名共享会话数据");
    row.set_subtitle("只分享匿名化数据，不分享账户信息或凭据");
    row.add_suffix(&sharing);
    row.set_activatable_widget(Some(&sharing));
    sharing.connect_active_notify({
        let client = client.clone();
        let loading = loading.clone();
        move |switch| {
            if loading.get() {
                return;
            }
            command(
                &client,
                json!({"op": "dataset_share", "enabled": switch.is_active()}),
            );
        }
    });
    group.add(&row);

    let chips_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    chips_box.set_margin_top(6);
    chips_box.set_margin_bottom(6);
    group.add(&chips_box);

    let rebuild_chips: Rc<dyn Fn()> = Rc::new({
        let chips_box = chips_box.clone();
        let excluded = excluded.clone();
        let client = client.clone();
        move || {
            while let Some(child) = chips_box.first_child() {
                chips_box.remove(&child);
            }
            let items = excluded.borrow().clone();
            for item in items {
                let chip = gtk::Button::with_label(&format!("{item}  ×"));
                chip.connect_clicked({
                    let excluded = excluded.clone();
                    let client = client.clone();
                    let chips_box = chips_box.clone();
                    let chip_ref = chip.clone();
                    let item = item.clone();
                    move |_| {
                        let next: Vec<String> = excluded
                            .borrow()
                            .iter()
                            .filter(|entry| *entry != &item)
                            .cloned()
                            .collect();
                        let next_for_state = next.clone();
                        let excluded = excluded.clone();
                        let chips_box = chips_box.clone();
                        let chip_ref = chip_ref.clone();
                        run_async_with(
                            client.clone(),
                            move |client| async move {
                                let response = client
                                    .command::<Value>(&json!({
                                        "op": "dataset_exclude",
                                        "projects": next
                                    }))
                                    .await?;
                                if !response.ok {
                                    return Err(
                                        std::io::Error::other("saving exclusions failed").into()
                                    );
                                }
                                Ok(())
                            },
                            move |result| {
                                if result.is_ok() {
                                    *excluded.borrow_mut() = next_for_state;
                                    chips_box.remove(&chip_ref);
                                }
                            },
                        );
                    }
                });
                chips_box.append(&chip);
            }
        }
    });

    run_async_with(
        client.clone(),
        |client| async move { Ok(client.state().await?.dataset) },
        {
            let sharing = sharing.clone();
            let loading = loading.clone();
            let excluded = excluded.clone();
            let rebuild_chips = rebuild_chips.clone();
            move |result| {
                match result {
                    Ok(dataset) => {
                        sharing.set_active(dataset.enabled);
                        *excluded.borrow_mut() = dataset.excluded_projects;
                        rebuild_chips();
                    }
                    Err(error) => eprintln!("Unable to read privacy settings: {error}"),
                }
                loading.set(false);
            }
        },
    );

    let project = gtk::Entry::new();
    project.set_placeholder_text(Some("项目名称"));
    add_widget(group, "永不共享的项目", "排除此项目的会话数据", &project);
    add_button(group, "添加排除项", "写入私密项目排除列表", {
        let client = client.clone();
        let project = project.clone();
        let excluded = excluded.clone();
        let rebuild_chips = rebuild_chips.clone();
        move || {
            let name = project.text().trim().to_string();
            if name.is_empty() {
                return;
            }
            let mut next = excluded.borrow().clone();
            if !next.iter().any(|entry| entry == &name) {
                next.push(name);
            }
            let next_for_state = next.clone();
            let excluded = excluded.clone();
            let project = project.clone();
            let rebuild_chips = rebuild_chips.clone();
            run_async_with(
                client.clone(),
                move |client| async move {
                    let response = client
                        .command::<Value>(&json!({
                            "op": "dataset_exclude",
                            "projects": next
                        }))
                        .await?;
                    if !response.ok {
                        return Err(
                            std::io::Error::other("saving project exclusions failed").into()
                        );
                    }
                    Ok(())
                },
                move |result| {
                    if result.is_ok() {
                        *excluded.borrow_mut() = next_for_state;
                        project.set_text("");
                        rebuild_chips();
                    }
                },
            );
        }
    });
    add_button(
        group,
        "查看隐私政策",
        "在默认浏览器中打开隐私政策",
        {
            let client = client.clone();
            move || {
                command(
                    &client,
                    json!({
                        "op": "open_external",
                        "url": "https://dsh-mizar.shirazu-nagisa.com/privacy"
                    }),
                );
            }
        },
    );
}

fn about(group: &adw::PreferencesGroup, client: KernelApiClient) {
    let version_row = adw::ActionRow::new();
    version_row.set_title("AGI Mizar");
    version_row.set_subtitle("正在读取版本与更新状态…");
    group.add(&version_row);

    let dev_switch = gtk::Switch::new();
    dev_switch.set_valign(gtk::Align::Center);
    let dev_loading = Rc::new(Cell::new(true));
    let dev_row = adw::ActionRow::new();
    dev_row.set_title("开发者模式");
    dev_row.set_subtitle("启用实验性中继覆盖与诊断选项");
    dev_row.add_suffix(&dev_switch);
    dev_row.set_activatable_widget(Some(&dev_switch));
    dev_switch.connect_active_notify({
        let client = client.clone();
        let dev_loading = dev_loading.clone();
        move |switch| {
            if dev_loading.get() {
                return;
            }
            command(
                &client,
                json!({"op": "set_developer_mode", "enabled": switch.is_active()}),
            );
        }
    });
    group.add(&dev_row);

    run_async_with(
        client.clone(),
        |client| async move {
            let state = client.state().await?;
            let dev = client
                .command::<DeveloperModeResponse>(&json!({"op": "developer_mode"}))
                .await
                .ok()
                .and_then(|resp| resp.value)
                .map(|v| v.enabled)
                .unwrap_or(false);
            let update = client.update_info().await.ok();
            Ok((state, dev, update))
        },
        {
            let version_row = version_row.clone();
            let dev_switch = dev_switch.clone();
            let dev_loading = dev_loading.clone();
            move |result| {
                match result {
                    Ok((state, dev_enabled, update)) => {
                        let update_note = match update {
                            Some(info) if info.available => {
                                format!("发现更新 {}", info.latest.unwrap_or_default())
                            }
                            Some(info) if !info.supported => "当前安装不支持自动更新".to_string(),
                            Some(_) => "当前已是最新版本".to_string(),
                            None => "未读取更新状态".to_string(),
                        };
                        version_row.set_subtitle(&format!(
                            "版本 {} · {} · {}",
                            state.version, state.platform, update_note
                        ));
                        dev_switch.set_active(dev_enabled);
                    }
                    Err(error) => version_row.set_subtitle(&format!("无法读取版本：{error}")),
                }
                dev_loading.set(false);
            }
        },
    );

    add_button(group, "检查更新", "检查是否有新版本可用", {
        let client = client.clone();
        let version_row = version_row.clone();
        move || {
            let version_row = version_row.clone();
            run_async_with(
                client.clone(),
                |client| async move { Ok(client.check_updates().await?) },
                move |result| match result {
                    Ok(update) => {
                        let text = if update.available {
                            format!("发现新版本 {}", update.latest.unwrap_or_default())
                        } else {
                            "当前已是最新版本".to_string()
                        };
                        version_row.set_subtitle(&text);
                    }
                    Err(error) => version_row.set_subtitle(&format!("更新检查失败：{error}")),
                },
            );
        }
    });
    add_button(
        group,
        "安装并重启",
        "安装已检查到的桌面端更新",
        {
            let client = client.clone();
            move || {
                run_async(client.clone(), |client| async move {
                    let _ = client.install_update().await?;
                    Ok(())
                });
            }
        },
    );
    for (title, url) in [
        ("GitHub", "https://github.com/DSH-Mizar-Dev/AGI-Mizar"),
        ("文档站", "https://dsh-mizar.shirazu-nagisa.com"),
        (
            "发布页",
            "https://github.com/DSH-Mizar-Dev/AGI-Mizar/releases",
        ),
    ] {
        let client = client.clone();
        add_button(group, title, url, move || {
            command(&client, json!({"op": "open_external", "url": url}));
        });
    }
}

fn add_widget<W: IsA<gtk::Widget>>(
    group: &adw::PreferencesGroup,
    title: &str,
    subtitle: &str,
    widget: &W,
) -> adw::ActionRow {
    let row = adw::ActionRow::new();
    row.set_title(title);
    row.set_subtitle(subtitle);
    widget.set_valign(gtk::Align::Center);
    row.add_suffix(widget);
    group.add(&row);
    row
}

fn add_button<F: Fn() + 'static>(
    group: &adw::PreferencesGroup,
    title: &str,
    subtitle: &str,
    callback: F,
) {
    let row = adw::ActionRow::new();
    row.set_title(title);
    row.set_subtitle(subtitle);
    let button = gtk::Button::with_label(title);
    button.set_valign(gtk::Align::Center);
    button.add_css_class("suggested-action");
    button.connect_clicked(move |_| callback());
    row.add_suffix(&button);
    group.add(&row);
}

fn add_switch(
    group: &adw::PreferencesGroup,
    title: &str,
    field: &'static str,
    client: KernelApiClient,
) {
    let row = adw::ActionRow::new();
    row.set_title(title);
    row.set_subtitle("读取桌面 shell 设置状态");
    let switch = gtk::Switch::new();
    let loading = Rc::new(Cell::new(true));
    switch.set_valign(gtk::Align::Center);
    row.add_suffix(&switch);
    row.set_activatable_widget(Some(&switch));
    let write_loading = loading.clone();
    let write_client = client.clone();
    switch.connect_active_notify(move |switch| {
        if write_loading.get() {
            return;
        }
        let mut patch = ShellSettingsPatchDto::default();
        match field {
            "launch_at_login" => patch.launch_at_login = Some(switch.is_active()),
            "show_dock_icon" => patch.show_dock_icon = Some(switch.is_active()),
            "tray_menu_only" => patch.tray_menu_only = Some(switch.is_active()),
            _ => return,
        }
        run_async(write_client.clone(), move |client| async move {
            client.update_shell_settings(&patch).await?;
            Ok(())
        });
    });
    group.add(&row);
    run_async_with(
        client,
        |client| async move { Ok(client.shell_settings().await?) },
        {
            let switch = switch.clone();
            let loading = loading.clone();
            move |result| {
                match result {
                    Ok(settings) => {
                        let active = match field {
                            "launch_at_login" => settings.launch_at_login,
                            "show_dock_icon" => settings.show_dock_icon,
                            "tray_menu_only" => settings.tray_menu_only,
                            _ => false,
                        };
                        switch.set_active(active);
                        switch.set_sensitive(settings.available);
                        if !settings.available {
                            row.set_subtitle("仅在 desktop shell 模式中可用");
                        } else {
                            row.set_subtitle("由 desktop shell 保存并应用");
                        }
                    }
                    Err(error) => {
                        row.set_subtitle(&format!("无法读取设置：{error}"));
                        switch.set_sensitive(false);
                    }
                }
                loading.set(false);
            }
        },
    );
}

fn command(client: &KernelApiClient, payload: Value) {
    let client = client.clone();
    run_async(client, move |client| async move {
        let response = client.command::<Value>(&payload).await?;
        if !response.ok {
            return Err(std::io::Error::other("kernel rejected the settings command").into());
        }
        Ok(())
    });
}

pub(crate) fn run_async<F, Fut>(client: KernelApiClient, action: F)
where
    F: FnOnce(KernelApiClient) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>>
        + Send
        + 'static,
{
    run_async_with(client, action, |result| {
        if let Err(error) = result {
            eprintln!("Settings request failed: {error}");
        }
    });
}

pub(crate) fn run_async_with<F, Fut, T, C>(client: KernelApiClient, action: F, callback: C)
where
    F: FnOnce(KernelApiClient) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T, Box<dyn std::error::Error + Send + Sync>>>
        + Send
        + 'static,
    T: Send + 'static,
    C: FnOnce(Result<T, String>) + 'static,
{
    let (sender, receiver) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("mizar-settings-request".into())
        .spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)
                .and_then(|runtime| runtime.block_on(action(client)))
                .map_err(|error| error.to_string());
            let _ = sender.send(result);
        });
    let mut callback = Some(callback);
    gtk::glib::timeout_add_local(std::time::Duration::from_millis(25), move || match receiver
        .try_recv()
    {
        Ok(result) => {
            if let Some(callback) = callback.take() {
                callback(result);
            }
            gtk::glib::ControlFlow::Break
        }
        Err(std::sync::mpsc::TryRecvError::Empty) => gtk::glib::ControlFlow::Continue,
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            if let Some(callback) = callback.take() {
                callback(Err("settings request task ended unexpectedly".into()));
            }
            gtk::glib::ControlFlow::Break
        }
    });
}
