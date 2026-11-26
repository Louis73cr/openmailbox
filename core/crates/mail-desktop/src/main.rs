//! Open Mailbox for the Linux desktop: GTK 4 / libadwaita. The mail core runs in this process
//! ("Sur cet ordinateur") or on an Open Mailbox server; both speak the mail-web RPC (api.rs).

mod api;
mod compose;
mod dialogs;
mod reader;

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use adw::prelude::*;
use api::{Client, Settings};
use gtk::{gdk, gio, glib};
use mail_ffi::*;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use webkit::prelude::*;

const APP_ID: &str = "fr.croci.openmailbox";
/// Secret meaning "the password the server keeps" (mail-web).
const STORED_SECRET: &str = "\u{0}stored";

static CLIENT: OnceLock<Arc<Client>> = OnceLock::new();

pub fn client() -> Arc<Client> {
    CLIENT.get().expect("client").clone()
}

/// One RPC on a worker thread; a rejected session sends the user back to the sign-in.
pub async fn rpc<T: DeserializeOwned + Send + 'static>(method: &'static str, args: Value) -> Result<T, String> {
    let client = client();
    let result = gio::spawn_blocking(move || client.call(method, args)).await.unwrap_or_else(|_| Err("erreur interne".into()));
    if result.as_ref().err().is_some_and(|error| error == api::SIGNED_OUT) {
        signed_out();
    }
    result
}

/// Fire and forget, errors as toasts.
fn act(method: &'static str, args: Value) {
    glib::spawn_future_local(async move {
        if let Err(error) = rpc::<Value>(method, args).await {
            toast(&error);
        }
    });
}

#[derive(Clone)]
enum Place {
    Unified,
    Mailbox(Mailbox),
}

impl Place {
    fn same(&self, other: &Place) -> bool {
        match (self, other) {
            (Place::Unified, Place::Unified) => true,
            (Place::Mailbox(a), Place::Mailbox(b)) => a.id == b.id,
            _ => false,
        }
    }

    /// Inbox-like lists are split into categories.
    fn categorized(&self) -> bool {
        match self {
            Place::Unified => true,
            Place::Mailbox(mailbox) => matches!(mailbox.role, Some(MailboxRole::Inbox)),
        }
    }
}

/// A row of the message list: a thread, or one message when searching.
#[derive(Clone)]
struct Item {
    key: String,
    thread_id: String,
    mailbox_id: String,
    latest: EmailSummary,
    count: u32,
    unread: bool,
    flagged: bool,
    attachment: bool,
}

impl From<ThreadSummary> for Item {
    fn from(thread: ThreadSummary) -> Item {
        Item {
            key: thread.key,
            thread_id: thread.thread_id,
            mailbox_id: thread.mailbox_id,
            count: thread.message_count,
            unread: thread.unread_count > 0,
            flagged: thread.is_flagged,
            attachment: thread.has_attachment,
            latest: thread.latest,
        }
    }
}

struct Open {
    item: Item,
    messages: Vec<(EmailSummary, Option<RenderedBody>)>,
}

pub struct Ui {
    app: adw::Application,
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    sidebar: gtk::ListBox,
    places: RefCell<Vec<Option<Place>>>,
    list: gtk::ListBox,
    list_title: adw::WindowTitle,
    categories: gtk::Box,
    spinner: gtk::Spinner,
    search_bar: gtk::SearchBar,
    search: gtk::SearchEntry,
    reader: webkit::WebView,
    reader_stack: gtk::Stack,
    flag_button: gtk::Button,
    place: RefCell<Place>,
    category: Cell<Option<Category>>,
    items: RefCell<Vec<Item>>,
    cursor: RefCell<Option<String>>,
    exhausted: Cell<bool>,
    loading: Cell<bool>,
    generation: Cell<u32>,
    accounts: RefCell<Vec<Account>>,
    open: RefCell<Option<Open>>,
    remote_allowed: RefCell<HashSet<String>>,
    syncing: RefCell<HashSet<String>>,
    failing: RefCell<HashSet<String>>,
    prompting: RefCell<HashSet<String>>,
    refresh_pending: Cell<bool>,
}

thread_local! {
    static UI: OnceCell<Rc<Ui>> = const { OnceCell::new() };
    static SIGNED_OUT: Cell<bool> = const { Cell::new(false) };
}

pub fn ui() -> Rc<Ui> {
    UI.with(|cell| cell.get().expect("ui").clone())
}

pub fn toast(message: &str) {
    UI.with(|cell| {
        if let Some(ui) = cell.get() {
            ui.toasts.add_toast(adw::Toast::builder().title(message).timeout(4).build());
        }
    });
}

/// Restarts the app once it has quit (mode or server changed).
fn restart(app: &adw::Application) {
    app.connect_shutdown(|_| {
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe).spawn();
        }
    });
    app.quit();
}

fn signed_out() {
    if SIGNED_OUT.replace(true) {
        return;
    }
    let ui = crate::ui();
    glib::spawn_future_local(async move {
        let current = Settings::load().unwrap_or_default();
        let mut settings = None;
        while settings.is_none() {
            settings = dialogs::choose_mode(ui.window.upcast_ref(), &current, true).await;
        }
        settings.unwrap().save();
        restart(&ui.app);
    });
}

fn main() -> glib::ExitCode {
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_activate(|app| {
        if let Some(window) = app.active_window() {
            window.present();
            return;
        }
        // Created now: an application without a window when `activate` returns quits.
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Open Mailbox")
            .default_width(1440)
            .default_height(900)
            .width_request(720)
            .height_request(500)
            .build();
        window.present();
        let app = app.clone();
        glib::spawn_future_local(async move {
            let mut settings = Settings::load();
            while settings.is_none() {
                settings = dialogs::choose_mode(window.upcast_ref(), &Settings::default(), false).await;
                if let Some(settings) = &settings {
                    settings.save();
                }
            }
            let settings = settings.unwrap();
            let client = match settings.server {
                Some(_) => match Client::remote(&settings) {
                    Some(client) => client,
                    None => {
                        let _ = std::fs::remove_file(glib::user_config_dir().join("openmailbox/settings.json"));
                        restart(&app);
                        return;
                    }
                },
                None => gio::spawn_blocking(Client::local).await.expect("local mail core"),
            };
            let _ = CLIENT.set(Arc::new(client));
            build(&app, window);
            start();
        });
    });
    app.run()
}

fn icon_button(icon: &str, tooltip: &str, action: &str) -> gtk::Button {
    gtk::Button::builder().icon_name(icon).tooltip_text(tooltip).action_name(action).build()
}

fn build(app: &adw::Application, window: adw::ApplicationWindow) {
    // Sidebar.
    let sidebar = gtk::ListBox::builder().css_classes(["navigation-sidebar"]).build();
    let sidebar_header = adw::HeaderBar::builder().show_end_title_buttons(false).build();
    let menu = gio::Menu::new();
    menu.append(Some("Ajouter un compte…"), Some("win.add-account"));
    menu.append(Some("Où sont mes mails…"), Some("win.mode"));
    if client().is_remote() {
        menu.append(Some("Se déconnecter du serveur"), Some("win.logout"));
    }
    sidebar_header.pack_end(&gtk::MenuButton::builder().icon_name("open-menu-symbolic").menu_model(&menu).tooltip_text("Menu").build());
    sidebar_header.pack_start(&icon_button("list-add-symbolic", "Ajouter un compte", "win.add-account"));
    let sidebar_view = adw::ToolbarView::new();
    sidebar_view.add_top_bar(&sidebar_header);
    sidebar_view.set_content(Some(&gtk::ScrolledWindow::builder().child(&sidebar).hscrollbar_policy(gtk::PolicyType::Never).build()));

    // Message list.
    let list = gtk::ListBox::builder().css_classes(["navigation-sidebar"]).build();
    let list_title = adw::WindowTitle::new("Boîte de réception", "");
    let spinner = gtk::Spinner::new();
    let list_header = adw::HeaderBar::builder().title_widget(&list_title).show_start_title_buttons(false).show_end_title_buttons(false).build();
    list_header.pack_start(&spinner);
    list_header.pack_end(&icon_button("mail-message-new-symbolic", "Nouveau message (c)", "win.compose"));
    list_header.pack_end(&icon_button("view-refresh-symbolic", "Synchroniser", "win.sync"));
    list_header.pack_end(&icon_button("system-search-symbolic", "Rechercher (/)", "win.search"));
    let search = gtk::SearchEntry::builder().placeholder_text("Rechercher dans tous les mails").hexpand(true).build();
    let search_bar = gtk::SearchBar::builder().child(&search).build();
    search_bar.connect_entry(&search);
    let categories = gtk::Box::builder().css_classes(["linked"]).halign(gtk::Align::Center).margin_top(6).margin_bottom(6).build();
    let mut first: Option<gtk::ToggleButton> = None;
    for (label, category) in [
        ("Principal", Some(Category::Primary)),
        ("Transactions", Some(Category::Transactions)),
        ("Mises à jour", Some(Category::Updates)),
        ("Promotions", Some(Category::Promotions)),
        ("Tout", None),
    ] {
        let button = gtk::ToggleButton::builder().label(label).css_classes(["flat"]).build();
        button.set_group(first.as_ref());
        if first.is_none() {
            button.set_active(true);
            first = Some(button.clone());
        }
        button.connect_toggled(move |button| {
            if button.is_active() {
                let ui = crate::ui();
                if ui.category.get() != category {
                    ui.category.set(category);
                    load_threads(true);
                }
            }
        });
        categories.append(&button);
    }
    let list_scroller = gtk::ScrolledWindow::builder().child(&list).hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).build();
    list_scroller.connect_edge_reached(|_, position| {
        if position == gtk::PositionType::Bottom {
            let ui = crate::ui();
            if !ui.exhausted.get() {
                load_threads(false);
            } else if let Place::Mailbox(mailbox) = &*ui.place.borrow()
                && ui.search.text().is_empty()
            {
                // Older mail is fetched from IMAP; MailboxesChanged then refreshes the list.
                act("loadOlder", json!([mailbox.id]));
            }
        }
    });
    let list_view = adw::ToolbarView::new();
    list_view.add_top_bar(&list_header);
    list_view.add_top_bar(&search_bar);
    list_view.add_top_bar(&categories);
    list_view.set_content(Some(&list_scroller));

    // Reader.
    let reader = reader::webview(link_clicked);
    let flag_button = icon_button("non-starred-symbolic", "Suivre (s)", "win.flag");
    let reader_header = adw::HeaderBar::builder().title_widget(&gtk::Label::new(None)).build();
    for (icon, tooltip, action) in [
        ("mail-reply-sender-symbolic", "Répondre (r)", "win.reply"),
        ("mail-reply-all-symbolic", "Répondre à tous (a)", "win.reply-all"),
        ("mail-forward-symbolic", "Transférer (f)", "win.forward"),
    ] {
        reader_header.pack_start(&icon_button(icon, tooltip, action));
    }
    reader_header.pack_end(&icon_button("user-trash-symbolic", "Supprimer (Suppr)", "win.delete"));
    reader_header.pack_end(&icon_button("package-x-generic-symbolic", "Archiver (e)", "win.archive"));
    reader_header.pack_end(&icon_button("mail-unread-symbolic", "Marquer comme non lu (u)", "win.unread"));
    reader_header.pack_end(&flag_button);
    let reader_stack = gtk::Stack::new();
    reader_stack.add_named(
        &adw::StatusPage::builder().icon_name("mail-read-symbolic").title("Aucun message sélectionné").build(),
        Some("empty"),
    );
    reader_stack.add_named(&reader, Some("thread"));
    let reader_view = adw::ToolbarView::new();
    reader_view.add_top_bar(&reader_header);
    reader_view.set_content(Some(&reader_stack));

    let inner = gtk::Paned::builder().start_child(&list_view).end_child(&reader_view).position(440).shrink_start_child(false).shrink_end_child(false).build();
    let outer = gtk::Paned::builder().start_child(&sidebar_view).end_child(&inner).position(260).shrink_start_child(false).shrink_end_child(false).build();
    sidebar_view.set_width_request(200);
    list_view.set_width_request(320);
    reader_view.set_width_request(360);
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&outer));
    window.set_content(Some(&toasts));

    let state = Rc::new(Ui {
        app: app.clone(),
        window: window.clone(),
        toasts,
        sidebar: sidebar.clone(),
        places: RefCell::default(),
        list: list.clone(),
        list_title,
        categories,
        spinner,
        search_bar: search_bar.clone(),
        search: search.clone(),
        reader,
        reader_stack,
        flag_button,
        place: RefCell::new(Place::Unified),
        category: Cell::new(Some(Category::Primary)),
        items: RefCell::default(),
        cursor: RefCell::default(),
        exhausted: Cell::new(false),
        loading: Cell::new(false),
        generation: Cell::new(0),
        accounts: RefCell::default(),
        open: RefCell::default(),
        remote_allowed: RefCell::default(),
        syncing: RefCell::default(),
        failing: RefCell::default(),
        prompting: RefCell::default(),
        refresh_pending: Cell::new(false),
    });
    UI.with(|cell| {
        let _ = cell.set(state);
    });

    sidebar.connect_row_selected(|_, row| {
        let Some(row) = row else { return };
        let ui = crate::ui();
        let place = ui.places.borrow().get(row.index() as usize).cloned().flatten();
        if let Some(place) = place
            && !place.same(&ui.place.borrow())
        {
            select_place(place);
        }
    });
    list.connect_row_selected(|_, row| {
        if let Some(row) = row {
            open_thread(row.index() as usize);
        }
    });
    search.connect_search_changed(|_| search_changed());
    search.connect_stop_search(|entry| {
        entry.set_text("");
        ui().search_bar.set_search_mode(false);
    });
    adw::StyleManager::default().connect_dark_notify(|_| render());

    // Actions and shortcuts (single keys, like the web desktop; ignored while typing).
    let actions: [(&str, fn()); 14] = [
        ("compose", || compose_with(compose::Kind::New, "")),
        ("reply", || compose_with(compose::Kind::Reply, "")),
        ("reply-all", || compose_with(compose::Kind::ReplyAll, "")),
        ("forward", || compose_with(compose::Kind::Forward, "")),
        ("archive", || move_open(Destination::Archive)),
        ("delete", || move_open(Destination::Trash)),
        ("flag", toggle_flag),
        ("unread", mark_unread),
        ("sync", || act("syncNow", json!([null]))),
        ("search", || {
            let ui = crate::ui();
            ui.search_bar.set_search_mode(true);
            ui.search.grab_focus();
        }),
        ("add-account", || dialogs::add_account(&ui().window)),
        ("mode", || {
            glib::spawn_future_local(async {
                let ui = crate::ui();
                let current = Settings::load().unwrap_or_default();
                if let Some(settings) = dialogs::choose_mode(ui.window.upcast_ref(), &current, false).await {
                    settings.save();
                    restart(&ui.app);
                }
            });
        }),
        ("logout", || {
            let ui = crate::ui();
            let client = client();
            glib::spawn_future_local(async move {
                let _ = gio::spawn_blocking(move || client.logout()).await;
                let mut settings = Settings::load().unwrap_or_default();
                settings.session_token = None;
                settings.refresh_token = None;
                settings.save();
                restart(&ui.app);
            });
        }),
        ("escape", || {
            let ui = crate::ui();
            if ui.search_bar.is_search_mode() {
                ui.search.set_text("");
                ui.search_bar.set_search_mode(false);
            } else {
                ui.list.unselect_all();
                close_reader();
            }
        }),
    ];
    for (name, run) in actions {
        let action = gio::SimpleAction::new(name, None);
        action.connect_activate(move |_, _| run());
        window.add_action(&action);
    }
    set_thread_actions(false);
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed(|controller, key, _, state| {
        let window = controller.widget().and_downcast::<gtk::Window>();
        let typing = window.and_then(|w| gtk::prelude::GtkWindowExt::focus(&w)).is_some_and(|focus| focus.is::<gtk::Text>() || focus.is::<gtk::TextView>());
        if typing || state.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK | gdk::ModifierType::SUPER_MASK) {
            return glib::Propagation::Proceed;
        }
        let action = match key {
            gdk::Key::Delete | gdk::Key::KP_Delete => "delete",
            gdk::Key::e => "archive",
            gdk::Key::r => "reply",
            gdk::Key::a => "reply-all",
            gdk::Key::f => "forward",
            gdk::Key::s => "flag",
            gdk::Key::u => "unread",
            gdk::Key::m => "unread",
            gdk::Key::c => "compose",
            gdk::Key::slash => "search",
            gdk::Key::Escape => "escape",
            gdk::Key::Down | gdk::Key::j => return step(1),
            gdk::Key::Up | gdk::Key::k => return step(-1),
            _ => return glib::Propagation::Proceed,
        };
        let _ = WidgetExt::activate_action(&ui().window, &format!("win.{action}"), None);
        glib::Propagation::Stop
    });
    window.add_controller(keys);
}

/// Arrow keys move through the list wherever the focus is.
fn step(delta: i32) -> glib::Propagation {
    let ui = crate::ui();
    let current = ui.list.selected_row().map(|row| row.index()).unwrap_or(-1);
    match ui.list.row_at_index((current + delta).max(0)) {
        Some(row) => {
            ui.list.select_row(Some(&row));
            row.grab_focus();
            glib::Propagation::Stop
        }
        None => glib::Propagation::Proceed,
    }
}

fn set_thread_actions(enabled: bool) {
    let window = ui().window.clone();
    for name in ["reply", "reply-all", "forward", "archive", "delete", "flag", "unread"] {
        if let Some(action) = window.lookup_action(name).and_downcast::<gio::SimpleAction>() {
            action.set_enabled(enabled);
        }
    }
}

/// Unlocks the accounts with the passwords the server keeps, then syncs and starts listening.
fn start() {
    let (sender, receiver) = async_channel::unbounded();
    client().events(sender);
    glib::spawn_future_local(async move {
        while let Ok(event) = receiver.recv().await {
            on_event(event);
        }
    });
    glib::spawn_future_local(async {
        refresh_sidebar().await;
        let accounts = ui().accounts.borrow().clone();
        for account in &accounts {
            match rpc::<bool>("hasSecret", json!([account.id])).await {
                Ok(true) => {
                    let _ = rpc::<()>("unlockAccount", json!([account.id, STORED_SECRET])).await;
                }
                Ok(false) => dialogs::ask_password(account.clone()),
                Err(_) => {}
            }
        }
        act("onForeground", json!([]));
        act("syncNow", json!([null]));
        load_threads(true);
        if accounts.is_empty() && !SIGNED_OUT.get() {
            dialogs::add_account(&ui().window);
        }
    });
    glib::timeout_add_seconds_local(60, || {
        glib::spawn_future_local(async {
            let Ok(found) = rpc::<Vec<NewMessage>>("checkNewMail", json!([5000])).await else { return };
            let ui = crate::ui();
            for message in found {
                let notification = gio::Notification::new(&reader::sender(&message.email));
                notification.set_body(message.email.subject.as_deref());
                ui.app.send_notification(Some(&format!("mail-{}", message.email.id)), &notification);
            }
        });
        glib::ControlFlow::Continue
    });
}

fn on_event(event: CoreEvent) {
    let ui = crate::ui();
    match event {
        CoreEvent::MailboxesChanged { .. } | CoreEvent::AccountsChanged => schedule_refresh(),
        CoreEvent::SyncState { account_id, status } => {
            match status {
                SyncStatus::Syncing => {
                    ui.syncing.borrow_mut().insert(account_id);
                }
                SyncStatus::Failed { message, .. } => {
                    ui.syncing.borrow_mut().remove(&account_id);
                    if ui.failing.borrow_mut().insert(account_id) {
                        toast(&format!("Synchronisation impossible : {message}"));
                    }
                }
                _ => {
                    ui.syncing.borrow_mut().remove(&account_id);
                    ui.failing.borrow_mut().remove(&account_id);
                }
            }
            ui.spinner.set_spinning(!ui.syncing.borrow().is_empty());
        }
        CoreEvent::AuthRequired { account_id } => {
            if let Some(account) = ui.accounts.borrow().iter().find(|a| a.id == account_id) {
                dialogs::ask_password(account.clone());
            }
        }
        CoreEvent::OpFailed { message, .. } => toast(&message),
    }
}

/// Changes from any client (another window, the web build, the sync) land here, coalesced.
fn schedule_refresh() {
    let ui = crate::ui();
    if ui.refresh_pending.replace(true) {
        return;
    }
    glib::timeout_add_local_once(Duration::from_millis(300), || {
        let ui = crate::ui();
        ui.refresh_pending.set(false);
        glib::spawn_future_local(refresh_sidebar());
        if ui.search.text().is_empty() {
            refresh_threads();
        }
        refresh_open_thread();
    });
}

pub async fn refresh_sidebar() {
    let (Ok(accounts), Ok(mailboxes)) = (rpc::<Vec<Account>>("listAccounts", json!([])).await, rpc::<Vec<Mailbox>>("listMailboxes", json!([null])).await)
    else {
        return;
    };
    let ui = crate::ui();
    let sidebar = &ui.sidebar;
    while let Some(row) = sidebar.row_at_index(0) {
        sidebar.remove(&row);
    }
    let mut places = vec![];
    let row = |icon: &str, label: &str, count: u32, depth: u32| {
        let line = gtk::Box::builder().spacing(10).margin_start(4 + 14 * depth as i32).build();
        line.append(&gtk::Image::from_icon_name(icon));
        line.append(&gtk::Label::builder().label(label).xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build());
        if count > 0 {
            line.append(&gtk::Label::builder().label(count.to_string()).css_classes(["dim-label", "caption"]).build());
        }
        line
    };
    let unread: u32 = mailboxes.iter().filter(|m| matches!(m.role, Some(MailboxRole::Inbox))).map(|m| m.unread_count).sum();
    sidebar.append(&row("mail-unread-symbolic", "Boîte de réception", unread, 0));
    places.push(Some(Place::Unified));
    for account in &accounts {
        let title = gtk::Label::builder()
            .label(if account.display_name.is_empty() { &account.email } else { &account.display_name })
            .xalign(0.0)
            .css_classes(["heading"])
            .margin_top(12)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .tooltip_text(&account.email)
            .build();
        let header = gtk::ListBoxRow::builder().child(&title).selectable(false).activatable(false).build();
        sidebar.append(&header);
        places.push(None);
        for mailbox in mailboxes.iter().filter(|m| m.account_id == account.id && m.selectable) {
            let icon = match mailbox.role {
                Some(MailboxRole::Inbox) => "mail-unread-symbolic",
                Some(MailboxRole::Sent) => "mail-send-symbolic",
                Some(MailboxRole::Drafts) => "document-edit-symbolic",
                Some(MailboxRole::Trash) => "user-trash-symbolic",
                Some(MailboxRole::Junk) => "dialog-warning-symbolic",
                Some(MailboxRole::Archive) => "package-x-generic-symbolic",
                Some(MailboxRole::Flagged) => "starred-symbolic",
                _ => "folder-symbolic",
            };
            let count = if matches!(mailbox.role, Some(MailboxRole::Trash | MailboxRole::Junk | MailboxRole::Sent)) { 0 } else { mailbox.unread_count };
            sidebar.append(&row(icon, &mailbox.name, count, mailbox.depth));
            places.push(Some(Place::Mailbox(mailbox.clone())));
        }
    }
    let current = ui.place.borrow().clone();
    let index = places.iter().position(|place| place.as_ref().is_some_and(|p| p.same(&current))).unwrap_or(0);
    *ui.places.borrow_mut() = places;
    *ui.accounts.borrow_mut() = accounts;
    sidebar.select_row(sidebar.row_at_index(index as i32).as_ref());
}

fn select_place(place: Place) {
    let ui = crate::ui();
    let (title, subtitle) = match &place {
        Place::Unified => ("Boîte de réception".to_owned(), "Tous les comptes".to_owned()),
        Place::Mailbox(mailbox) => (
            mailbox.name.clone(),
            ui.accounts.borrow().iter().find(|a| a.id == mailbox.account_id).map(|a| a.email.clone()).unwrap_or_default(),
        ),
    };
    ui.list_title.set_title(&title);
    ui.list_title.set_subtitle(&subtitle);
    ui.categories.set_visible(place.categorized());
    if let Place::Mailbox(mailbox) = &place {
        act("openMailbox", json!([mailbox.id]));
    }
    *ui.place.borrow_mut() = place;
    ui.search.set_text("");
    load_threads(true);
}

fn thread_content(item: &Item) -> gtk::Box {
    let bold = |label: &gtk::Label| {
        if item.unread {
            label.add_css_class("heading");
        }
    };
    let top = gtk::Box::builder().spacing(6).build();
    let sender = gtk::Label::builder().label(reader::sender(&item.latest)).xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build();
    bold(&sender);
    top.append(&sender);
    if item.count > 1 {
        top.append(&gtk::Label::builder().label(item.count.to_string()).css_classes(["dim-label", "caption"]).build());
    }
    if item.attachment {
        top.append(&gtk::Image::from_icon_name("mail-attachment-symbolic"));
    }
    if item.flagged {
        top.append(&gtk::Image::builder().icon_name("starred-symbolic").css_classes(["warning"]).build());
    }
    top.append(&gtk::Label::builder().label(reader::date(item.latest.received_at, false)).css_classes(["dim-label", "caption"]).build());
    let subject = gtk::Label::builder()
        .label(item.latest.subject.as_deref().filter(|s| !s.is_empty()).unwrap_or("(sans objet)"))
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    bold(&subject);
    let preview = gtk::Label::builder()
        .label(item.latest.preview.as_deref().unwrap_or("").replace('\n', " "))
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .css_classes(["dim-label", "caption"])
        .build();
    let content = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(2).margin_top(6).margin_bottom(6).margin_start(6).margin_end(6).build();
    content.append(&top);
    content.append(&subject);
    content.append(&preview);
    content
}

fn redraw_row(index: usize) {
    let ui = crate::ui();
    let item = ui.items.borrow().get(index).cloned();
    if let (Some(item), Some(row)) = (item, ui.list.row_at_index(index as i32)) {
        row.set_child(Some(&thread_content(&item)));
    }
}

fn set_items(items: Vec<Item>, append: bool) {
    let ui = crate::ui();
    let open_key = ui.open.borrow().as_ref().map(|open| open.item.key.clone());
    if !append {
        while let Some(row) = ui.list.row_at_index(0) {
            ui.list.remove(&row);
        }
        ui.items.borrow_mut().clear();
    }
    for item in items {
        let row = gtk::ListBoxRow::builder().child(&thread_content(&item)).build();
        ui.list.append(&row);
        let selected = open_key.as_deref() == Some(item.key.as_str());
        ui.items.borrow_mut().push(item);
        if selected {
            ui.list.select_row(Some(&row));
        }
    }
}

fn scope() -> ThreadScope {
    match &*ui().place.borrow() {
        Place::Unified => ThreadScope::Unified,
        Place::Mailbox(mailbox) => ThreadScope::Mailbox { mailbox_id: mailbox.id.clone() },
    }
}

/// First page (`reset`) or the next one.
fn load_threads(reset: bool) {
    let ui = crate::ui();
    if reset {
        ui.generation.set(ui.generation.get() + 1);
        *ui.cursor.borrow_mut() = None;
        ui.exhausted.set(false);
        ui.loading.set(false);
    }
    if ui.loading.get() || ui.exhausted.get() {
        return;
    }
    ui.loading.set(true);
    let generation = ui.generation.get();
    let category = if ui.place.borrow().categorized() { ui.category.get() } else { None };
    let args = json!([scope(), ThreadFilter::default(), category, *ui.cursor.borrow(), 50]);
    glib::spawn_future_local(async move {
        let page = rpc::<ThreadPage>("listThreads", args).await;
        let ui = crate::ui();
        if ui.generation.get() != generation {
            return;
        }
        ui.loading.set(false);
        match page {
            Ok(page) => {
                ui.exhausted.set(page.next_cursor.is_none());
                *ui.cursor.borrow_mut() = page.next_cursor;
                set_items(page.threads.into_iter().map(Item::from).collect(), !reset);
            }
            Err(error) => toast(&error),
        }
    });
}

/// Reloads what is shown (as many threads as loaded), keeping the selection.
fn refresh_threads() {
    let ui = crate::ui();
    ui.generation.set(ui.generation.get() + 1);
    let generation = ui.generation.get();
    let limit = ui.items.borrow().len().max(50);
    let category = if ui.place.borrow().categorized() { ui.category.get() } else { None };
    let args = json!([scope(), ThreadFilter::default(), category, null, limit]);
    glib::spawn_future_local(async move {
        let Ok(page) = rpc::<ThreadPage>("listThreads", args).await else { return };
        let ui = crate::ui();
        if ui.generation.get() != generation {
            return;
        }
        ui.loading.set(false);
        ui.exhausted.set(page.next_cursor.is_none());
        *ui.cursor.borrow_mut() = page.next_cursor;
        set_items(page.threads.into_iter().map(Item::from).collect(), false);
    });
}

fn search_changed() {
    let ui = crate::ui();
    let query = ui.search.text().to_string();
    if query.trim().is_empty() {
        load_threads(true);
        return;
    }
    ui.generation.set(ui.generation.get() + 1);
    let generation = ui.generation.get();
    ui.exhausted.set(true);
    glib::spawn_future_local(async move {
        let hits = rpc::<Vec<SearchHit>>("search", json!([query, 100, []])).await;
        let ui = crate::ui();
        if ui.generation.get() != generation {
            return;
        }
        match hits {
            Ok(hits) => set_items(
                hits.into_iter()
                    .map(|hit| Item {
                        key: format!("search-{}", hit.email.id),
                        thread_id: hit.email.thread_id.clone(),
                        mailbox_id: hit.mailbox_id,
                        count: 1,
                        unread: !hit.email.is_seen,
                        flagged: hit.email.is_flagged,
                        attachment: hit.email.has_attachment,
                        latest: hit.email,
                    })
                    .collect(),
                false,
            ),
            Err(error) => toast(&error),
        }
    });
}

fn close_reader() {
    let ui = crate::ui();
    *ui.open.borrow_mut() = None;
    ui.reader_stack.set_visible_child_name("empty");
    set_thread_actions(false);
}

fn open_thread(index: usize) {
    let ui = crate::ui();
    let Some(item) = ui.items.borrow().get(index).cloned() else { return };
    if ui.open.borrow().as_ref().is_some_and(|open| open.item.key == item.key) {
        return;
    }
    *ui.open.borrow_mut() = Some(Open { item: item.clone(), messages: vec![] });
    ui.flag_button.set_icon_name(if item.flagged { "starred-symbolic" } else { "non-starred-symbolic" });
    set_thread_actions(true);
    ui.reader_stack.set_visible_child_name("thread");
    ui.reader.load_html("", None);
    if item.unread {
        act("setThreadKeywords", json!([item.mailbox_id, item.thread_id, [Keyword::Seen], []]));
        ui.items.borrow_mut()[index].unread = false;
        redraw_row(index);
    }
    glib::spawn_future_local(load_messages(item));
}

/// Fetches the thread's messages and bodies (in parallel) and shows them.
async fn load_messages(item: Item) {
    let Ok(emails) = rpc::<Vec<EmailSummary>>("threadEmails", json!([item.thread_id, item.mailbox_id])).await else {
        return;
    };
    let unchanged = ui().open.borrow().as_ref().is_some_and(|open| {
        open.item.key == item.key && !open.messages.is_empty() && open.messages.iter().map(|(e, _)| &e.id).eq(emails.iter().map(|e| &e.id))
    });
    if unchanged {
        return;
    }
    let pending: Vec<_> = emails
        .iter()
        .map(|email| {
            let (client, id) = (client(), email.id.clone());
            gio::spawn_blocking(move || client.call::<RenderedBody>("body", json!([id])))
        })
        .collect();
    let mut messages = vec![];
    for (email, body) in emails.into_iter().zip(pending) {
        messages.push((email, body.await.ok().and_then(Result::ok)));
    }
    let ui = crate::ui();
    let mut open = ui.open.borrow_mut();
    if let Some(open) = open.as_mut().filter(|open| open.item.key == item.key) {
        open.messages = messages;
    } else {
        return;
    }
    drop(open);
    render();
}

fn refresh_open_thread() {
    let item = ui().open.borrow().as_ref().map(|open| open.item.clone());
    if let Some(item) = item {
        glib::spawn_future_local(load_messages(item));
    }
}

fn render() {
    let ui = crate::ui();
    let open = ui.open.borrow();
    let Some(open) = open.as_ref() else { return };
    if open.messages.is_empty() {
        return;
    }
    let subject = open.messages.last().and_then(|(email, _)| email.subject.clone()).unwrap_or_else(|| "(sans objet)".into());
    let html = reader::page(&subject, &open.messages, &ui.remote_allowed.borrow(), adw::StyleManager::default().is_dark());
    ui.reader.load_html(&html, None);
}

fn link_clicked(uri: String) {
    if let Some(email_id) = uri.strip_prefix("omb://remote/") {
        ui().remote_allowed.borrow_mut().insert(email_id.to_owned());
        render();
    } else if let Some(rest) = uri.strip_prefix("omb://attachment/") {
        let Some((email_id, index)) = rest.split_once('/') else { return };
        let (email_id, index) = (email_id.to_owned(), index.parse().unwrap_or(0));
        glib::spawn_future_local(async move {
            let client = client();
            match gio::spawn_blocking(move || client.download(&email_id, index)).await {
                Ok(Ok(path)) => {
                    toast(&format!("Enregistré dans {}", path.parent().map(|p| p.display().to_string()).unwrap_or_default()));
                    api::open_externally(&path.to_string_lossy());
                }
                Ok(Err(error)) => toast(&format!("Pièce jointe indisponible : {error}")),
                Err(_) => {}
            }
        });
    } else if let Some(address) = uri.strip_prefix("mailto:") {
        compose_with(compose::Kind::New, address.split('?').next().unwrap_or(""));
    } else if uri.starts_with("https://") || uri.starts_with("http://") {
        api::open_externally(&uri);
    }
}

fn compose_with(kind: compose::Kind, to: &str) {
    let ui = crate::ui();
    let source = match kind {
        compose::Kind::New => None,
        _ => match ui.open.borrow().as_ref().and_then(|open| open.messages.last().cloned()) {
            Some(message) => Some(message),
            None => return,
        },
    };
    let accounts = ui.accounts.borrow().clone();
    compose::open(&ui.window, &accounts, kind, source, to);
}

/// Archive or trash; the next thread opens, like the web desktop.
fn move_open(destination: Destination) {
    let ui = crate::ui();
    let Some(item) = ui.open.borrow().as_ref().map(|open| open.item.clone()) else { return };
    let index = ui.items.borrow().iter().position(|i| i.key == item.key);
    if let Some(index) = index {
        ui.items.borrow_mut().remove(index);
        if let Some(row) = ui.list.row_at_index(index as i32) {
            ui.list.remove(&row);
        }
        close_reader();
        let next = ui.list.row_at_index(index as i32).or_else(|| ui.list.row_at_index(index as i32 - 1));
        ui.list.select_row(next.as_ref());
    } else {
        close_reader();
    }
    act("moveThread", json!([item.mailbox_id, item.thread_id, destination, 0]));
}

fn toggle_flag() {
    let ui = crate::ui();
    let Some(item) = ui.open.borrow().as_ref().map(|open| open.item.clone()) else { return };
    let flagged = !item.flagged;
    let (add, remove) = if flagged { (vec![Keyword::Flagged], vec![]) } else { (vec![], vec![Keyword::Flagged]) };
    act("setThreadKeywords", json!([item.mailbox_id, item.thread_id, add, remove]));
    if let Some(open) = ui.open.borrow_mut().as_mut() {
        open.item.flagged = flagged;
    }
    ui.flag_button.set_icon_name(if flagged { "starred-symbolic" } else { "non-starred-symbolic" });
    let index = ui.items.borrow().iter().position(|i| i.key == item.key);
    if let Some(index) = index {
        ui.items.borrow_mut()[index].flagged = flagged;
        redraw_row(index);
    }
}

fn mark_unread() {
    let ui = crate::ui();
    let Some(item) = ui.open.borrow().as_ref().map(|open| open.item.clone()) else { return };
    act("setThreadKeywords", json!([item.mailbox_id, item.thread_id, [], [Keyword::Seen]]));
    let index = ui.items.borrow().iter().position(|i| i.key == item.key);
    if let Some(index) = index {
        ui.items.borrow_mut()[index].unread = true;
        redraw_row(index);
    }
    ui.list.unselect_all();
    close_reader();
}
