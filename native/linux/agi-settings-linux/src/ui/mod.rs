mod demos;
mod tabs;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::gdk;
use gtk::prelude::*;
use gtk4 as gtk;

use crate::client::KernelApiClient;
use crate::launch::{should_use_native_gui, LaunchOptions};
use crate::models::{AccountResponse, SettingsHistory, SettingsSearch, SettingsTab};
use crate::theme::{accent_css, ColorScheme};

const NAV_TABS: [SettingsTab; 7] = [
    SettingsTab::Server,
    SettingsTab::Devices,
    SettingsTab::Approval,
    SettingsTab::Appearance,
    SettingsTab::Startup,
    SettingsTab::Privacy,
    SettingsTab::About,
];

pub fn run() {
    let (options, token) = match LaunchOptions::from_env_args() {
        Ok(options) => options,
        Err(error) => {
            eprintln!("agi-mizar-settings: {error}");
            return;
        }
    };
    if !should_use_native_gui(
        std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
        std::env::var("DISPLAY").ok().as_deref(),
        std::env::var("MIZAR_FORCE_WEB_SETTINGS").ok().as_deref(),
    ) {
        eprintln!(
            "No graphical display is available; use `agi-mizar-web settings` for the web fallback."
        );
        return;
    }

    let application = adw::Application::builder()
        .application_id("me.shirazu.agimizar.Settings")
        .build();
    application.connect_activate(move |application| {
        if let Err(error) = build_window(application, &options, &token) {
            eprintln!("agi-mizar-settings: could not create settings window: {error}");
        }
    });
    application.run_with_args::<&str>(&[]);
}

fn build_window(
    application: &adw::Application,
    options: &LaunchOptions,
    token: &str,
) -> Result<(), String> {
    let client =
        KernelApiClient::new(&options.base_url, token).map_err(|error| error.to_string())?;
    let style_manager = adw::StyleManager::default();
    style_manager.set_color_scheme(match ColorScheme::from_theme(&options.theme) {
        ColorScheme::Default => adw::ColorScheme::Default,
        ColorScheme::ForceLight => adw::ColorScheme::ForceLight,
        ColorScheme::ForceDark => adw::ColorScheme::ForceDark,
    });
    let provider = gtk::CssProvider::new();
    provider.load_from_string(&accent_css(options.accent, style_manager.is_dark()));
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }

    let start_tab = options.tab.unwrap_or(SettingsTab::Account);
    let history = Rc::new(RefCell::new(SettingsHistory::new(start_tab)));
    let syncing_nav = Rc::new(Cell::new(false));

    let split = adw::NavigationSplitView::new();
    split.set_sidebar_width_fraction(0.30);
    split.set_min_sidebar_width(220.0);
    split.set_max_sidebar_width(300.0);
    split.set_vexpand(true);

    let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 0);
    sidebar.add_css_class("navigation-sidebar");

    let search_entry = gtk::SearchEntry::new();
    search_entry.set_placeholder_text(Some("搜索设置"));
    let search_bar = gtk::SearchBar::new();
    search_bar.set_child(Some(&search_entry));
    let sidebar_header = adw::HeaderBar::new();
    let search_button = gtk::ToggleButton::new();
    search_button.set_child(Some(&gtk::Image::from_icon_name("system-search-symbolic")));
    search_button.set_tooltip_text(Some("搜索设置（Ctrl+F）"));
    sidebar_header.pack_end(&search_button);
    search_button.connect_toggled({
        let search_bar = search_bar.clone();
        move |button| search_bar.set_search_mode(button.is_active())
    });
    search_bar.connect_entry(&search_entry);
    sidebar.append(&sidebar_header);
    sidebar.append(&search_bar);

    let account_list = gtk::ListBox::new();
    account_list.add_css_class("navigation-sidebar");
    account_list.set_selection_mode(gtk::SelectionMode::None);
    let account_avatar = adw::Avatar::new(38, Some("M"), true);
    let account_row = adw::ActionRow::new();
    account_row.set_title("AGI Mizar 账户");
    account_row.set_subtitle("正在连接内核…");
    account_row.set_activatable(true);
    account_row.add_prefix(&account_avatar);
    account_list.append(&account_row);
    sidebar.append(&account_list);

    let navigation = gtk::ListBox::new();
    navigation.add_css_class("navigation-sidebar");
    navigation.set_selection_mode(gtk::SelectionMode::Single);

    let content_stack = gtk::Stack::new();
    content_stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    content_stack.set_transition_duration(160);
    content_stack.set_vexpand(true);

    for tab in SettingsTab::ALL {
        let page = tabs::build_tab(tab, client.clone(), provider.clone());
        content_stack.add_named(&page, Some(tab_key(tab)));
    }

    let back_button = gtk::Button::from_icon_name("go-previous-symbolic");
    let forward_button = gtk::Button::from_icon_name("go-next-symbolic");
    back_button.set_tooltip_text(Some("后退（Alt+←）"));
    forward_button.set_tooltip_text(Some("前进（Alt+→）"));
    back_button.set_sensitive(false);
    forward_button.set_sensitive(false);
    let title = gtk::Label::new(Some(start_tab.label()));
    title.add_css_class("title");
    let header = adw::HeaderBar::new();
    header.pack_start(&back_button);
    header.pack_start(&forward_button);
    header.set_title_widget(Some(&title));

    let mut nav_rows: Vec<(SettingsTab, gtk::ListBoxRow)> = Vec::with_capacity(NAV_TABS.len());
    let mut separator_rows: Vec<gtk::ListBoxRow> = Vec::new();
    for (index, tab) in NAV_TABS.into_iter().enumerate() {
        // 3 logical groups matching macOS & Windows:
        // (Server, Devices, Approval) | (Appearance, Startup) | (Privacy, About)
        if index == 3 || index == 5 {
            let sep_row = gtk::ListBoxRow::new();
            sep_row.set_selectable(false);
            sep_row.set_activatable(false);
            let sep = gtk::Separator::new(gtk::Orientation::Horizontal);
            sep.set_margin_top(6);
            sep.set_margin_bottom(6);
            sep_row.set_child(Some(&sep));
            navigation.append(&sep_row);
            separator_rows.push(sep_row);
        }
        let row = gtk::ListBoxRow::new();
        let row_box = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row_box.set_margin_top(6);
        row_box.set_margin_bottom(6);
        row_box.set_margin_start(8);
        row_box.set_margin_end(8);
        let icon = gtk::Image::from_icon_name(tab.symbolic_icon());
        let label = gtk::Label::new(Some(tab.label()));
        label.set_halign(gtk::Align::Start);
        label.set_hexpand(true);
        row_box.append(&icon);
        row_box.append(&label);
        row.set_child(Some(&row_box));
        navigation.append(&row);
        nav_rows.push((tab, row));
    }
    let nav_rows = Rc::new(nav_rows);
    let separator_rows = Rc::new(separator_rows);

    let select_tab: Rc<dyn Fn(SettingsTab, bool)> = Rc::new({
        let history = history.clone();
        let syncing_nav = syncing_nav.clone();
        let stack = content_stack.clone();
        let title = title.clone();
        let back = back_button.clone();
        let forward = forward_button.clone();
        let navigation = navigation.clone();
        let nav_rows = nav_rows.clone();
        move |tab, record_history| {
            if record_history {
                history.borrow_mut().navigate(tab);
            }
            stack.set_visible_child_name(tab_key(tab));
            title.set_label(tab.label());
            back.set_sensitive(history.borrow().can_back());
            forward.set_sensitive(history.borrow().can_forward());
            syncing_nav.set(true);
            if let Some((_, row)) = nav_rows.iter().find(|(item, _)| *item == tab) {
                navigation.select_row(Some(row));
            } else {
                navigation.unselect_all();
            }
            syncing_nav.set(false);
        }
    });

    account_row.connect_activated({
        let select_tab = select_tab.clone();
        move |_| select_tab(SettingsTab::Account, true)
    });

    navigation.connect_row_selected({
        let syncing_nav = syncing_nav.clone();
        let nav_rows = nav_rows.clone();
        let select_tab = select_tab.clone();
        move |_, selected| {
            if syncing_nav.get() {
                return;
            }
            let Some(selected) = selected else {
                return;
            };
            if let Some((tab, _)) = nav_rows.iter().find(|(_, row)| row == selected) {
                select_tab(*tab, true);
            }
        }
    });

    search_entry.connect_search_changed({
        let account_list = account_list.clone();
        let nav_rows = nav_rows.clone();
        let separator_rows = separator_rows.clone();
        move |entry| {
            let query = entry.text().to_string();
            let has_query = !query.trim().is_empty();
            account_list.set_visible(SettingsSearch::matches(SettingsTab::Account, &query));
            for sep in separator_rows.iter() {
                sep.set_visible(!has_query);
            }
            for (tab, row) in nav_rows.iter() {
                row.set_visible(SettingsSearch::matches(*tab, &query));
            }
        }
    });

    let scrolled_nav = gtk::ScrolledWindow::new();
    scrolled_nav.set_vexpand(true);
    scrolled_nav.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scrolled_nav.set_child(Some(&navigation));
    sidebar.append(&scrolled_nav);

    let sidebar_page = adw::NavigationPage::new(&sidebar, "设置");

    let detail = gtk::Box::new(gtk::Orientation::Vertical, 0);
    detail.append(&header);
    detail.append(&content_stack);
    let detail_page = adw::NavigationPage::new(&detail, "AGI Mizar 设置");

    select_tab(start_tab, false);

    back_button.connect_clicked({
        let history = history.clone();
        let select_tab = select_tab.clone();
        move |_| {
            if let Some(tab) = history.borrow_mut().back() {
                select_tab(tab, false);
            }
        }
    });
    forward_button.connect_clicked({
        let history = history.clone();
        let select_tab = select_tab.clone();
        move |_| {
            if let Some(tab) = history.borrow_mut().forward() {
                select_tab(tab, false);
            }
        }
    });

    split.set_sidebar(Some(&sidebar_page));
    split.set_content(Some(&detail_page));
    let window = adw::ApplicationWindow::builder()
        .application(application)
        .title("设置")
        .default_width(840)
        .default_height(640)
        .content(&split)
        .build();
    window.set_size_request(720, 520);

    let key_controller = gtk::EventControllerKey::new();
    key_controller.connect_key_pressed({
        let search_bar = search_bar.clone();
        let search_entry = search_entry.clone();
        let history = history.clone();
        let select_tab = select_tab.clone();
        let window_ref = window.clone();
        move |_, key, _, modifiers| {
            if modifiers.contains(gdk::ModifierType::CONTROL_MASK) && key == gdk::Key::f {
                search_bar.set_search_mode(true);
                search_entry.grab_focus();
                return gtk::glib::Propagation::Stop;
            }
            if modifiers.contains(gdk::ModifierType::CONTROL_MASK) && key == gdk::Key::w {
                window_ref.close();
                return gtk::glib::Propagation::Stop;
            }
            if modifiers.contains(gdk::ModifierType::ALT_MASK) && key == gdk::Key::Left {
                if let Some(tab) = history.borrow_mut().back() {
                    select_tab(tab, false);
                }
                return gtk::glib::Propagation::Stop;
            }
            if modifiers.contains(gdk::ModifierType::ALT_MASK) && key == gdk::Key::Right {
                if let Some(tab) = history.borrow_mut().forward() {
                    select_tab(tab, false);
                }
                return gtk::glib::Propagation::Stop;
            }
            gtk::glib::Propagation::Proceed
        }
    });
    window.add_controller(key_controller);

    tabs::run_async_with(
        client.clone(),
        |client| async move {
            let state = client.state().await?;
            let account = client
                .command::<AccountResponse>(&serde_json::json!({"op": "account"}))
                .await?;
            Ok((state, account.value.and_then(|value| value.user)))
        },
        {
            let account_row = account_row.clone();
            let account_avatar = account_avatar.clone();
            move |result| match result {
                Ok((state, Some(user))) => {
                    account_avatar.set_text(Some(&user.username));
                    account_row.set_title(&user.username);
                    account_row.set_subtitle(&format!("{} · {}", user.plan, state.version));
                }
                Ok((state, None)) => {
                    account_row.set_title("尚未登录");
                    account_row.set_subtitle(&format!("点击登录 · {}", state.version));
                }
                Err(_) => {
                    account_row.set_subtitle("内核暂不可用");
                }
            }
        },
    );

    let (stop_sender, stop_receiver) = tokio::sync::watch::channel(false);
    let event_client = client.clone();
    std::thread::Builder::new()
        .name("mizar-settings-events".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("Settings event runtime failed: {error}");
                    return;
                }
            };
            runtime.block_on(event_client.run_event_loop(|_| {}, stop_receiver));
        })
        .map_err(|error| error.to_string())?;
    window.connect_close_request(move |_| {
        let _ = stop_sender.send(true);
        gtk::glib::Propagation::Proceed
    });
    window.present();
    Ok(())
}

fn tab_key(tab: SettingsTab) -> &'static str {
    match tab {
        SettingsTab::Account => "account",
        SettingsTab::Server => "server",
        SettingsTab::Devices => "devices",
        SettingsTab::Approval => "approval",
        SettingsTab::Appearance => "appearance",
        SettingsTab::Startup => "startup",
        SettingsTab::Privacy => "privacy",
        SettingsTab::About => "about",
    }
}
