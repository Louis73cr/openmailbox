//! Open Mailbox for the Linux desktop: GTK 4 / libadwaita. The mail core runs in this process
//! ("Sur cet ordinateur") or on an Open Mailbox server; both speak the mail-web RPC (api.rs).

mod api;
mod avatars;
mod backends;
mod compose;
mod devices;
mod dialogs;
mod reader;
mod settings;
mod vault;

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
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

static CLIENT: OnceLock<Arc<backends::Router>> = OnceLock::new();

pub fn client() -> Arc<backends::Router> {
    CLIENT.get().expect("client").clone()
}

/// One RPC on a worker thread; a rejected session sends the user back to the sign-in.
pub async fn rpc<T: DeserializeOwned + Send + 'static>(method: &'static str, args: Value) -> Result<T, String> {
    let client = client();
    let result = gio::spawn_blocking(move || client.call(method, args)).await.unwrap_or_else(|_| Err("erreur interne".into()));
    // Device sync's own changes go through `Client::call`, not here: no loop.
    if result.is_ok() && matches!(method, "addAccount" | "removeAccount" | "renameAccount" | "updatePassword") {
        devices::request_sync();
    }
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

/// Favorites (every inbox: all, unread, flagged) or one folder.
#[derive(Clone)]
enum Place {
    Unified,
    Unread,
    Flagged,
    Mailbox(Mailbox),
}

impl Place {
    fn same(&self, other: &Place) -> bool {
        match (self, other) {
            (Place::Mailbox(a), Place::Mailbox(b)) => a.id == b.id,
            _ => std::mem::discriminant(self) == std::mem::discriminant(other),
        }
    }

    /// Inbox-like lists are split into categories.
    fn categorized(&self) -> bool {
        match self {
            Place::Unified => true,
            Place::Mailbox(mailbox) => matches!(mailbox.role, Some(MailboxRole::Inbox)),
            Place::Unread | Place::Flagged => false,
        }
    }

    fn filter(&self) -> ThreadFilter {
        ThreadFilter { unread: matches!(self, Place::Unread), flagged: matches!(self, Place::Flagged), ..ThreadFilter::default() }
    }
}

/// What the message list drags onto a folder (the selection moves).
const DRAG_MARKER: &str = "openmailbox/selection";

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

type Messages = Vec<(EmailSummary, Option<RenderedBody>)>;

struct Open {
    item: Item,
    messages: Messages,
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
    search: gtk::SearchEntry,
    search_scope: gtk::Box,
    search_all: Cell<bool>,
    reader: webkit::WebView,
    reader_stack: gtk::Stack,
    empty_page: adw::StatusPage,
    flag_button: gtk::Button,
    move_button: gtk::MenuButton,
    /// Rows being rebuilt: selection changes are not the user's.
    rebuilding: Cell<bool>,
    mailboxes: RefCell<Vec<Mailbox>>,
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
    /// Lists the user left, by email id (the reader's banners).
    unsubscribed: RefCell<std::collections::HashMap<String, UnsubscribeStatus>>,
    syncing: RefCell<HashSet<String>>,
    failing: RefCell<HashSet<String>>,
    prompting: RefCell<HashSet<String>>,
    refresh_pending: Cell<bool>,
}

thread_local! {
    /// Never dropped: dropping the window's widgets in the thread-local destructor emitted
    /// selection signals whose handlers reached for this dead cell (abort at quit).
    static UI: OnceCell<std::mem::ManuallyDrop<Rc<Ui>>> = const { OnceCell::new() };
    /// The last toast and when: a burst of failing requests (no network) shows it once.
    static LAST_TOAST: RefCell<Option<(String, std::time::Instant)>> = const { RefCell::new(None) };
    static SIGNED_OUT: Cell<bool> = const { Cell::new(false) };
    /// New-mail notifications still shown by GNOME: the Ubuntu dock counts them on the icon.
    static NOTIFIED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// The server does not know `scheduledSends` (not updated yet).
    static NO_OUTBOX: Cell<bool> = const { Cell::new(false) };
    /// Sidebar sections folded by the user ("favorites" or an account id), kept across refreshes.
    // ponytail: in memory only, every section opens again at launch; save it in settings if wanted.
    static COLLAPSED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

pub fn ui() -> Rc<Ui> {
    UI.with(|cell| Rc::clone(cell.get().expect("ui")))
}

/// Shows `toast` in place of the one on screen: toasts otherwise queue up behind each other, and
/// libadwaita stops their countdown while the window is unfocused or the pointer is over them.
pub fn show_toast(overlay: &adw::ToastOverlay, toast: adw::Toast) {
    thread_local! {
        static SHOWN: RefCell<Option<adw::Toast>> = const { RefCell::new(None) };
    }
    SHOWN.with(|shown| {
        if let Some(previous) = shown.replace(Some(toast.clone())) {
            previous.dismiss();
        }
    });
    let seconds = toast.timeout().max(1);
    let weak = toast.downgrade();
    glib::timeout_add_seconds_local_once(seconds + 1, move || {
        if let Some(toast) = weak.upgrade() {
            toast.dismiss();
        }
    });
    overlay.add_toast(toast);
}

pub fn toast(message: &str) {
    let repeated = LAST_TOAST.with(|last| {
        let mut last = last.borrow_mut();
        let repeated = last.as_ref().is_some_and(|(text, at)| text == message && at.elapsed() < Duration::from_secs(15));
        if !repeated {
            *last = Some((message.to_owned(), std::time::Instant::now()));
        }
        repeated
    });
    if repeated {
        return;
    }
    if let Some(toasts) = settings::toasts() {
        toasts.add_toast(adw::Toast::builder().title(message).timeout(4).build());
        return;
    }
    UI.with(|cell| {
        if let Some(ui) = cell.get() {
            show_toast(&ui.toasts, adw::Toast::builder().title(message).timeout(4).build());
        }
    });
}

static RESTART: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Restarts the app once it has quit (mode or server changed): `main` execs itself after `run`,
/// once this process no longer holds the app's D-Bus name (a child spawned at shutdown found it
/// still taken and failed to register).
fn restart(app: &adw::Application) {
    RESTART.store(true, std::sync::atomic::Ordering::Relaxed);
    app.quit();
}

fn signed_out() {
    if SIGNED_OUT.replace(true) {
        return;
    }
    let ui = crate::ui();
    glib::spawn_future_local(async move {
        let current = Settings::without_secrets().unwrap_or_default();
        let mut settings = None;
        while settings.is_none() {
            settings = dialogs::choose_mode(ui.window.upcast_ref(), &current, true).await;
        }
        settings.unwrap().save();
        restart(&ui.app);
    });
}

/// A spinner and a title: what the window shows while something loads.
fn loading_page(title: &str) -> adw::StatusPage {
    let busy = gtk::Spinner::builder().spinning(true).width_request(32).height_request(32).halign(gtk::Align::Center).build();
    adw::StatusPage::builder().title(title).child(&busy).build()
}

/// This computer's mail, the vault unlocked first when encryption is on; `None`: give up.
pub(crate) async fn open_local(window: &adw::ApplicationWindow) -> Option<Client> {
    // Encryption is opt-in (Préférences → Sécurité).
    let mut keys = None;
    if vault::exists(&api::data_dir()) {
        let Some(vault) = dialogs::unlock_vault(window.upcast_ref()).await else {
            return None;
        };
        let dir = api::data_dir();
        let vault = if vault::disable_requested(&dir) {
            match gio::spawn_blocking(move || (vault::disable(&dir, &vault), vault)).await {
                Ok((Ok(()), _)) => None,
                Ok((Err(error), vault)) => {
                    dialogs::alert(window.upcast_ref(), "Le chiffrement reste activé", &format!("Vos mails n'ont pas pu être déchiffrés : {error}")).await;
                    Some(vault)
                }
                Err(_) => {
                    return None;
                }
            }
        } else {
            Some(vault)
        };
        if let Some(vault) = vault {
            keys = Some(vault::keys(&vault));
            let _ = vault::OPEN.set(std::sync::Mutex::new(vault));
        }
    }
    window.set_content(Some(&loading_page("Ouverture de vos mails…")));
    let opened = gio::spawn_blocking(move || Client::local(keys.as_ref().map(|(database, secrets)| (&**database, &**secrets))));
    match opened.await.unwrap_or_else(|_| Err("erreur interne".into())) {
        Ok(client) => Some(client),
        Err(error) => {
            dialogs::alert(window.upcast_ref(), "Impossible d'ouvrir vos mails", &error).await;
            None
        }
    }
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
        window.set_content(Some(&loading_page("Ouverture d'Open Mailbox…")));
        // Looking at the app clears its notifications (and so the dock's counter).
        window.connect_is_active_notify(|window| {
            if window.is_active() {
                withdraw_notifications();
            }
        });
        window.present();
        let app = app.clone();
        glib::spawn_future_local(async move {
            // The keyring can take seconds right after the session opens: not on the main loop.
            let mut settings = gio::spawn_blocking(Settings::load).await.ok().flatten();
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
                None => match open_local(&window).await {
                    Some(client) => client,
                    None => {
                        app.quit();
                        return;
                    }
                },
            };
            let remote = client.is_remote();
            let _ = CLIENT.set(Arc::new(backends::Router::new(client)));
            // Signed in to a server, the accounts kept on this computer show up too.
            if remote && api::data_dir().join(api::LOCAL_USER).join("mail").exists()
                && let Some(local) = open_local(&window).await
            {
                crate::client().set_local(local);
            }
            build(&app, window);
            start();
        });
    });
    app.connect_startup(shortcuts);
    let code = app.run();
    if RESTART.load(std::sync::atomic::Ordering::Relaxed) {
        drop(app);
        if let Ok(exe) = std::env::current_exe() {
            use std::os::unix::process::CommandExt;
            eprintln!("restart failed: {}", std::process::Command::new(exe).exec());
        }
    }
    code
}

/// Mail-app shortcuts; the single-key ones (like the web desktop) are in `build`.
fn shortcuts(app: &adw::Application) {
    let quit = gio::SimpleAction::new("quit", None);
    quit.connect_activate(glib::clone!(#[weak] app, move |_, _| app.quit()));
    app.add_action(&quit);
    for (action, keys) in [
        ("app.quit", &["<Control>q"][..]),
        ("win.compose", &["<Control>n"]),
        ("win.reply", &["<Control>r"]),
        ("win.reply-all", &["<Control><Shift>r"]),
        ("win.forward", &["<Control><Shift>f"]),
        ("win.archive", &["<Control><Alt>a"]),
        ("win.junk", &["<Control><Shift>j"]),
        ("win.unread", &["<Control><Shift>u"]),
        ("win.flag", &["<Control><Shift>l"]),
        ("win.open-window", &["<Control>o"]),
        ("win.search", &["<Control>f"]),
        ("win.sync", &["<Control><Shift>n"]),
        ("win.preferences", &["<Control>comma"]),
    ] {
        app.set_accels_for_action(action, keys);
    }
}

fn icon_button(icon: &str, tooltip: &str, action: &str) -> gtk::Button {
    gtk::Button::builder().icon_name(icon).tooltip_text(tooltip).action_name(action).build()
}

fn linked(buttons: &[gtk::Button]) -> gtk::Box {
    let group = gtk::Box::builder().css_classes(["linked"]).build();
    for button in buttons {
        group.append(button);
    }
    group
}

/// Hex of the web's `ACCOUNT_COLORS` (src/theme.ts).
const ACCOUNT_COLORS: [&str; 8] = ["#109be6", "#34c759", "#ff9500", "#af52de", "#ff2d55", "#5ac8fa", "#ffcc00", "#8e8e93"];

fn load_style() {
    thread_local!(static PROVIDER: gtk::CssProvider = gtk::CssProvider::new());
    let provider = PROVIDER.with(Clone::clone);
    let mut css = String::new();
    if !adw::StyleManager::default().is_dark() {
        css.push_str(include_str!("style-light.css"));
    }
    css.push_str(include_str!("style.css"));
    for (index, color) in ACCOUNT_COLORS.iter().enumerate() {
        css.push_str(&format!(".omb-account-{index} {{ background: {color}; }}\n"));
    }
    provider.load_from_string(&css);
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(&display, &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    }
}

fn build(app: &adw::Application, window: adw::ApplicationWindow) {
    load_style();
    settings::apply_theme();
    adw::StyleManager::default().connect_dark_notify(|_| load_style());
    // Sidebar: favorites, then each account's folders.
    let sidebar = gtk::ListBox::builder().css_classes(["omb-sidebar"]).build();
    let sidebar_header = adw::HeaderBar::builder().show_end_title_buttons(false).title_widget(&gtk::Label::new(None)).build();
    sidebar_header.pack_end(&icon_button("emblem-system-symbolic", "Réglages (Ctrl+,)", "win.preferences"));
    sidebar_header.pack_start(&icon_button("list-add-symbolic", "Ajouter un compte", "win.add-account"));
    sidebar_header.pack_start(&icon_button("view-refresh-symbolic", "Relever le courrier (Ctrl+Maj+N)", "win.sync"));
    let sidebar_view = adw::ToolbarView::new();
    sidebar_view.add_top_bar(&sidebar_header);
    sidebar_view.set_content(Some(&gtk::ScrolledWindow::builder().child(&sidebar).hscrollbar_policy(gtk::PolicyType::Never).build()));

    // A toolbar over the list and one over the reader: the divider between them runs to the top.
    let list_title = adw::WindowTitle::new("Boîte de réception", "");
    let spinner = gtk::Spinner::new();
    let list_header = adw::HeaderBar::builder().show_end_title_buttons(false).title_widget(&gtk::Label::new(None)).build();
    list_header.pack_start(&list_title);
    list_header.pack_start(&spinner);
    list_header.pack_end(&icon_button("mail-message-new-symbolic", "Nouveau message (Ctrl+N)", "win.compose"));
    let header = adw::HeaderBar::builder().show_start_title_buttons(false).title_widget(&gtk::Label::new(None)).build();
    let search = gtk::SearchEntry::builder().placeholder_text("Rechercher").width_chars(18).build();
    let flag_button = icon_button("non-starred-symbolic", "Important (Ctrl+Maj+L)", "win.flag");
    let move_button = gtk::MenuButton::builder().icon_name("folder-symbolic").tooltip_text("Déplacer vers").build();
    move_button.set_create_popup_func(|button| button.set_menu_model(Some(&move_menu())));
    header.pack_end(&search);
    header.pack_end(&flag_button);
    header.pack_end(&icon_button("mail-unread-symbolic", "Marquer comme lu / non lu (Ctrl+Maj+U)", "win.unread"));
    header.pack_end(&move_button);
    header.pack_end(&linked(&[
        icon_button("package-x-generic-symbolic", "Archiver (e)", "win.archive"),
        icon_button("user-trash-symbolic", "Supprimer (Suppr)", "win.delete"),
        icon_button("dialog-warning-symbolic", "Indésirable (Ctrl+Maj+J)", "win.junk"),
    ]));
    header.pack_end(&linked(&[
        icon_button("mail-reply-sender-symbolic", "Répondre (Ctrl+R)", "win.reply"),
        icon_button("mail-reply-all-symbolic", "Répondre à tous (Ctrl+Maj+R)", "win.reply-all"),
        icon_button("mail-forward-symbolic", "Transférer (Ctrl+Maj+F)", "win.forward"),
    ]));

    // Message list.
    let list = gtk::ListBox::builder().css_classes(["omb-list"]).selection_mode(gtk::SelectionMode::Multiple).activate_on_single_click(false).build();
    let search_scope = gtk::Box::builder().css_classes(["linked"]).halign(gtk::Align::Center).margin_top(6).margin_bottom(6).visible(false).build();
    let everywhere = gtk::ToggleButton::builder().label("Toutes les boîtes").active(true).build();
    let here = gtk::ToggleButton::builder().label("Boîte actuelle").group(&everywhere).build();
    everywhere.connect_toggled(|button| {
        ui().search_all.set(button.is_active());
        search_changed();
    });
    search_scope.append(&everywhere);
    search_scope.append(&here);
    let categories = gtk::Box::builder().css_classes(["omb-tabs"]).build();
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
    list_view.add_top_bar(&search_scope);
    list_view.add_top_bar(&categories);
    list_view.set_content(Some(&list_scroller));

    // Reader.
    let reader = reader::webview(link_clicked);
    let reader_stack = gtk::Stack::new();
    let empty_page = adw::StatusPage::builder().icon_name("mail-read-symbolic").title("Aucun message sélectionné").build();
    reader_stack.add_named(&empty_page, Some("empty"));
    reader_stack.add_named(&loading_page("Chargement du message…"), Some("loading"));
    reader_stack.add_named(&reader, Some("thread"));

    let reader_view = adw::ToolbarView::new();
    reader_view.add_top_bar(&header);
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
        search: search.clone(),
        search_scope,
        search_all: Cell::new(true),
        reader,
        reader_stack,
        empty_page,
        flag_button,
        move_button: move_button.clone(),
        rebuilding: Cell::new(false),
        mailboxes: RefCell::default(),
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
        unsubscribed: RefCell::default(),
        syncing: RefCell::default(),
        failing: RefCell::default(),
        prompting: RefCell::default(),
        refresh_pending: Cell::new(false),
    });
    UI.with(|cell| {
        let _ = cell.set(std::mem::ManuallyDrop::new(state));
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
    // Ctrl/Shift-click and Ctrl+A select several; double-click or Enter opens a window.
    list.connect_selected_rows_changed(|_| selection_changed());
    list.connect_row_activated(|_, _| open_window());
    let context = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
    context.connect_pressed(|gesture, _, x, y| {
        let ui = crate::ui();
        let Some(row) = ui.list.row_at_y(y as i32) else { return };
        if !row.is_selected() {
            select_only(Some(&row));
        }
        gesture.set_state(gtk::EventSequenceState::Claimed);
        popup_menu(&ui.list, &message_menu(), x, y);
    });
    list.add_controller(context);
    let drag = gtk::DragSource::builder().actions(gdk::DragAction::MOVE).build();
    drag.connect_prepare(|_, _, y| {
        let ui = crate::ui();
        let row = ui.list.row_at_y(y as i32)?;
        if !row.is_selected() {
            select_only(Some(&row));
        }
        Some(gdk::ContentProvider::for_value(&DRAG_MARKER.to_value()))
    });
    drag.connect_drag_begin(|_, drag| {
        let count = ui().list.selected_rows().len();
        let label = if count == 1 { "1 message".to_owned() } else { format!("{count} messages") };
        gtk::DragIcon::for_drag(drag).set_child(Some(&gtk::Label::builder().label(label).css_classes(["card", "heading"]).build()));
    });
    list.add_controller(drag);
    search.connect_search_changed(|_| search_changed());
    search.connect_stop_search(|entry| entry.set_text(""));
    adw::StyleManager::default().connect_dark_notify(|_| render());

    let actions: [(&str, fn()); 19] = [
        ("compose", || compose_with(compose::Kind::New, "")),
        ("reply", || compose_with(compose::Kind::Reply, "")),
        ("reply-all", || compose_with(compose::Kind::ReplyAll, "")),
        ("forward", || compose_with(compose::Kind::Forward, "")),
        ("archive", || move_selected(Destination::Archive)),
        ("delete", || move_selected(Destination::Trash)),
        ("junk", || move_selected(Destination::Junk)),
        ("flag", toggle_flag),
        ("unread", toggle_unread),
        ("open-window", open_window),
        ("sync", || act("syncNow", json!([null]))),
        ("search", || {
            ui().search.grab_focus();
        }),
        ("select-all", || ui().list.select_all()),
        ("preferences", || {
            dialogs::preferences(&ui().window, "accounts");
        }),
        ("add-account", || dialogs::add_account(&ui().window)),
        ("preferences-servers", || {
            dialogs::preferences(&ui().window, "servers");
        }),
        ("mode", || {
            glib::spawn_future_local(async {
                let ui = crate::ui();
                let current = Settings::without_secrets().unwrap_or_default();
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
                let _ = gio::spawn_blocking(move || {
                    client.logout();
                    let mut settings = Settings::load().unwrap_or_default();
                    settings.session_token = None;
                    settings.refresh_token = None;
                    settings.save(); // also takes the refresh token out of the keyring
                    // Next launch asks again where the mail is, instead of "session expirée".
                    let _ = std::fs::remove_file(api::settings_path());
                })
                .await;
                restart(&ui.app);
            });
        }),
        ("escape", || {
            let ui = crate::ui();
            if !ui.search.text().is_empty() {
                ui.search.set_text("");
            } else {
                ui.list.unselect_all();
            }
        }),
    ];
    for (name, run) in actions {
        let action = gio::SimpleAction::new(name, None);
        action.connect_activate(move |_, _| run());
        window.add_action(&action);
    }
    // Folder actions from the menus (the parameter is a mailbox or account id).
    let targeted: [(&str, fn(String)); 6] = [
        ("new-folder", |account_id| settings::new_folder(account_id, None)),
        ("new-subfolder", |mailbox_id| {
            let account = ui().mailboxes.borrow().iter().find(|m| m.id == mailbox_id).map(|m| m.account_id.clone());
            if let Some(account_id) = account {
                settings::new_folder(account_id, Some(mailbox_id));
            }
        }),
        ("move-to", |mailbox_id| move_selected(Destination::Mailbox { mailbox_id })),
        ("sync-account", |account_id| act("syncNow", json!([account_id]))),
        ("load-older", |mailbox_id| act("loadOlder", json!([mailbox_id]))),
        ("mark-all-read", mark_all_read),
    ];
    for (name, run) in targeted {
        let action = gio::SimpleAction::new(name, Some(glib::VariantTy::STRING));
        action.connect_activate(move |_, target| {
            if let Some(id) = target.and_then(|t| t.get::<String>()) {
                run(id);
            }
        });
        window.add_action(&action);
    }
    update_actions();
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed(|controller, key, _, state| {
        let window = controller.widget().and_downcast::<gtk::Window>();
        let typing = window.and_then(|w| gtk::prelude::GtkWindowExt::focus(&w)).is_some_and(|focus| focus.is::<gtk::Text>() || focus.is::<gtk::TextView>());
        if typing {
            return glib::Propagation::Proceed;
        }
        let action = if state.contains(gdk::ModifierType::CONTROL_MASK) {
            match key {
                gdk::Key::a => "select-all",
                _ => return glib::Propagation::Proceed,
            }
        } else if state.intersects(gdk::ModifierType::ALT_MASK | gdk::ModifierType::SUPER_MASK) {
            return glib::Propagation::Proceed;
        } else {
            match key {
                gdk::Key::Delete | gdk::Key::KP_Delete | gdk::Key::BackSpace => "delete",
                gdk::Key::e => "archive",
                gdk::Key::r => "reply",
                gdk::Key::a => "reply-all",
                gdk::Key::f => "forward",
                gdk::Key::s => "flag",
                gdk::Key::u | gdk::Key::m => "unread",
                gdk::Key::c => "compose",
                gdk::Key::slash => "search",
                gdk::Key::Escape => "escape",
                gdk::Key::Down | gdk::Key::j => return step(1, state.contains(gdk::ModifierType::SHIFT_MASK)),
                gdk::Key::Up | gdk::Key::k => return step(-1, state.contains(gdk::ModifierType::SHIFT_MASK)),
                _ => return glib::Propagation::Proceed,
            }
        };
        let _ = WidgetExt::activate_action(&ui().window, &format!("win.{action}"), None);
        glib::Propagation::Stop
    });
    window.add_controller(keys);
    // Ctrl+A selects every mail wherever the focus is: before the reader (which would select the
    // mail's text) and the sidebar (which keeps Ctrl+A to itself) see it. Text fields and dialogs keep it.
    let select_all = gtk::EventControllerKey::builder().propagation_phase(gtk::PropagationPhase::Capture).build();
    select_all.connect_key_pressed(|controller, key, _, state| {
        if !state.contains(gdk::ModifierType::CONTROL_MASK) || !matches!(key, gdk::Key::a | gdk::Key::A) {
            return glib::Propagation::Proceed;
        }
        let Some(window) = controller.widget().and_downcast::<adw::ApplicationWindow>() else { return glib::Propagation::Proceed };
        let typing = gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|focus| focus.is::<gtk::Text>() || focus.is::<gtk::TextView>());
        if typing || window.visible_dialog().is_some() {
            return glib::Propagation::Proceed;
        }
        ui().list.select_all();
        glib::Propagation::Stop
    });
    window.add_controller(select_all);
}

/// Arrow keys move through the list wherever the focus is; Shift extends the selection.
fn step(delta: i32, extend: bool) -> glib::Propagation {
    let ui = crate::ui();
    let selected = ui.list.selected_rows().iter().map(|row| row.index()).collect::<Vec<_>>();
    let current = if delta > 0 { selected.iter().max() } else { selected.iter().min() }.copied().unwrap_or(-1);
    match ui.list.row_at_index((current + delta).max(0)) {
        Some(row) => {
            if !extend {
                ui.list.unselect_all();
            }
            ui.list.select_row(Some(&row));
            row.grab_focus();
            glib::Propagation::Stop
        }
        None => glib::Propagation::Proceed,
    }
}

fn select_only(row: Option<&gtk::ListBoxRow>) {
    let ui = crate::ui();
    ui.list.unselect_all();
    ui.list.select_row(row);
}

/// The selected rows' items, in list order.
fn selected_items() -> Vec<Item> {
    let ui = crate::ui();
    let items = ui.items.borrow();
    let mut indexes: Vec<usize> = ui.list.selected_rows().iter().map(|row| row.index() as usize).collect();
    indexes.sort_unstable();
    indexes.into_iter().filter_map(|index| items.get(index).cloned()).collect()
}

/// One message opens in the reader; several show their count.
fn selection_changed() {
    let ui = crate::ui();
    if ui.rebuilding.get() {
        return;
    }
    let rows = ui.list.selected_rows();
    if let [row] = rows.as_slice() {
        open_thread(row.index() as usize);
    } else {
        *ui.open.borrow_mut() = None;
        ui.empty_page.set_title(&match rows.len() {
            0 => "Aucun message sélectionné".to_owned(),
            count => format!("{count} messages sélectionnés"),
        });
        ui.empty_page.set_description(ui.accounts.borrow().is_empty().then_some("Ajoutez un compte mail avec le bouton + ou depuis le menu."));
        ui.reader_stack.set_visible_child_name("empty");
    }
    update_actions();
}

fn update_actions() {
    let ui = crate::ui();
    let selected = selected_items();
    let one = ui.open.borrow().is_some();
    for (name, enabled) in [
        ("reply", one),
        ("reply-all", one),
        ("forward", one),
        ("open-window", !selected.is_empty()),
        ("archive", !selected.is_empty()),
        ("delete", !selected.is_empty()),
        ("junk", !selected.is_empty()),
        ("flag", !selected.is_empty()),
        ("unread", !selected.is_empty()),
        ("move-to", !selected.is_empty()),
    ] {
        if let Some(action) = ui.window.lookup_action(name).and_downcast::<gio::SimpleAction>() {
            action.set_enabled(enabled);
        }
    }
    ui.move_button.set_sensitive(!selected.is_empty());
    let flagged = !selected.is_empty() && selected.iter().all(|item| item.flagged);
    ui.flag_button.set_icon_name(if flagged { "starred-symbolic" } else { "non-starred-symbolic" });
}

fn menu_item(label: &str, action: &str, target: &str) -> gio::MenuItem {
    let item = gio::MenuItem::new(Some(label), None);
    item.set_action_and_target_value(Some(action), Some(&target.to_variant()));
    item
}

fn popup_menu(parent: &impl IsA<gtk::Widget>, menu: &gio::Menu, x: f64, y: f64) {
    let popover = gtk::PopoverMenu::from_model(Some(menu));
    popover.set_parent(parent);
    popover.set_has_arrow(false);
    popover.set_halign(gtk::Align::Start);
    popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
    // Unparented after the clicked item's action has run.
    popover.connect_closed(|popover| {
        let popover = popover.clone();
        glib::idle_add_local_once(move || popover.unparent());
    });
    popover.popup();
}

/// The folders of the selection's account.
fn move_menu() -> gio::Menu {
    let ui = crate::ui();
    let menu = gio::Menu::new();
    let account = selected_items().first().map(|item| item.latest.account_id.clone());
    for mailbox in ui.mailboxes.borrow().iter().filter(|m| m.selectable && Some(&m.account_id) == account.as_ref()) {
        menu.append_item(&menu_item(&format!("{}{}", "   ".repeat(mailbox.depth as usize), mailbox.name), "win.move-to", &mailbox.id));
    }
    menu
}

fn message_menu() -> gio::Menu {
    let selected = selected_items();
    let section = |entries: &[(&str, &str)]| {
        let section = gio::Menu::new();
        for (label, action) in entries {
            section.append(Some(label), Some(action));
        }
        section
    };
    let menu = gio::Menu::new();
    menu.append_section(None, &section(&[("Ouvrir dans une fenêtre", "win.open-window")]));
    menu.append_section(None, &section(&[("Répondre", "win.reply"), ("Répondre à tous", "win.reply-all"), ("Transférer", "win.forward")]));
    let read = if selected.iter().any(|item| item.unread) { "Marquer comme lu" } else { "Marquer comme non lu" };
    let flag = if selected.iter().all(|item| item.flagged) { "Retirer des importants" } else { "Marquer comme important" };
    menu.append_section(None, &section(&[(read, "win.unread"), (flag, "win.flag")]));
    let moves = section(&[("Archiver", "win.archive"), ("Indésirable", "win.junk"), ("Supprimer", "win.delete")]);
    moves.insert_submenu(0, Some("Déplacer vers"), &move_menu());
    menu.append_section(None, &moves);
    menu
}

/// Right-click menu of a sidebar row.
fn on_context_click(row: &gtk::ListBoxRow, menu: impl Fn() -> gio::Menu + 'static) {
    let click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
    click.connect_pressed(move |gesture, _, x, y| {
        gesture.set_state(gtk::EventSequenceState::Claimed);
        if let Some(row) = gesture.widget() {
            popup_menu(&row, &menu(), x, y);
        }
    });
    row.add_controller(click);
}

/// A click on a section heading folds or unfolds its rows.
fn collapsible(header: &gtk::ListBoxRow, chevron: &gtk::Image, key: String, rows: Vec<gtk::ListBoxRow>) {
    let apply = {
        let chevron = chevron.clone();
        move |collapsed: bool| {
            chevron.set_icon_name(Some(if collapsed { "pan-end-symbolic" } else { "pan-down-symbolic" }));
            rows.iter().for_each(|row| row.set_visible(!collapsed));
        }
    };
    apply(COLLAPSED.with(|set| set.borrow().contains(&key)));
    let click = gtk::GestureClick::builder().button(gdk::BUTTON_PRIMARY).build();
    click.connect_released(move |_, _, _, _| {
        let collapsed = COLLAPSED.with(|set| {
            let mut set = set.borrow_mut();
            if !set.remove(&key) {
                set.insert(key.clone());
            }
            set.contains(&key)
        });
        apply(collapsed);
    });
    header.add_controller(click);
    header.set_cursor_from_name(Some("pointer"));
}

/// Messages dragged from the list onto this sidebar row go there.
fn on_drop(row: &gtk::ListBoxRow, destination: Destination) {
    let target = gtk::DropTarget::new(glib::Type::STRING, gdk::DragAction::MOVE);
    target.connect_drop(move |_, value, _, _| {
        if value.get::<String>().ok().as_deref() != Some(DRAG_MARKER) {
            return false;
        }
        move_selected(destination.clone());
        true
    });
    row.add_controller(target);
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
        devices::start();
        if accounts.is_empty() && !SIGNED_OUT.get() {
            devices::welcome().await;
        }
    });
    glib::timeout_add_seconds_local(60, || {
        glib::spawn_future_local(async {
            let Ok(found) = rpc::<Vec<NewMessage>>("checkNewMail", json!([5000])).await else { return };
            let ui = crate::ui();
            let prefs = settings::prefs();
            for message in found {
                if !prefs.notifications || prefs.silenced.contains(&message.email.account_id) {
                    continue;
                }
                let notification = gio::Notification::new(&reader::sender_with_address(&message.email));
                notification.set_body(message.email.subject.as_deref());
                let id = format!("mail-{}", message.email.id);
                ui.app.send_notification(Some(&id), &notification);
                NOTIFIED.with_borrow_mut(|ids| ids.push(id));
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
    // Longer while syncing: a big sync would otherwise redraw the list for every batch of mails.
    let delay = if ui.syncing.borrow().is_empty() { 300 } else { 1500 };
    glib::timeout_add_local_once(Duration::from_millis(delay), || {
        let ui = crate::ui();
        ui.refresh_pending.set(false);
        glib::spawn_future_local(refresh_sidebar());
        if ui.search.text().is_empty() {
            refresh_threads();
        }
        refresh_open_thread();
    });
}

fn withdraw_notifications() {
    let Some(app) = gio::Application::default() else { return };
    for id in NOTIFIED.take() {
        app.withdraw_notification(&id);
    }
}

/// The dock badge: the inbox unread total, through the Unity launcher API that the Ubuntu dock reads.
/// Without it the dock counts the app's pending notifications instead (one per new mail seen while it ran).
fn set_launcher_count(count: u32) {
    let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) else { return };
    let props = glib::VariantDict::new(None);
    props.insert("count", i64::from(count));
    props.insert("count-visible", count > 0);
    let args = glib::Variant::tuple_from_iter([format!("application://{APP_ID}.desktop").to_variant(), props.end()]);
    let _ = bus.emit_signal(None, "/fr/croci/openmailbox", "com.canonical.Unity.LauncherEntry", "Update", Some(&args));
}

pub async fn refresh_sidebar() {
    let (Ok(accounts), Ok(mailboxes)) = (rpc::<Vec<Account>>("listAccounts", json!([])).await, rpc::<Vec<Mailbox>>("listMailboxes", json!([null])).await)
    else {
        return;
    };
    // Messages waiting for their time: a click lists them, each can be called back.
    // An older server has no outbox: asked once, then left alone (each miss is a 404 that the
    // server's anti-scan counts).
    let scheduled = if NO_OUTBOX.get() {
        vec![]
    } else {
        rpc::<Vec<ScheduledSend>>("scheduledSends", json!([])).await.unwrap_or_else(|_| {
            NO_OUTBOX.set(true);
            vec![]
        })
    };
    // No await below: the rows are replaced within one frame (an await here showed a half-empty
    // sidebar for a network round trip, and let two refreshes interleave).
    let ui = crate::ui();
    let sidebar = &ui.sidebar;
    let scroll = sidebar.ancestor(gtk::ScrolledWindow::static_type()).and_downcast::<gtk::ScrolledWindow>().map(|scroller| {
        let adjustment = scroller.vadjustment();
        let value = adjustment.value();
        (adjustment, value)
    });
    while let Some(row) = sidebar.row_at_index(0) {
        sidebar.remove(&row);
    }
    let mut places = vec![];
    let row = |icon: &str, label: &str, count: u32, depth: u32| {
        let line = gtk::Box::builder().spacing(8).margin_start(14 * depth as i32).build();
        line.append(&gtk::Image::builder().icon_name(icon).pixel_size(16).css_classes(["omb-icon"]).build());
        let title = gtk::Label::builder().label(label).xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build();
        if count > 0 {
            title.add_css_class("heading");
        }
        line.append(&title);
        if count > 0 {
            line.append(&gtk::Label::builder().label(count.to_string()).css_classes(["omb-count"]).build());
        }
        gtk::ListBoxRow::builder().child(&line).build()
    };
    let heading = |label: &str, tooltip: &str, color: Option<u32>, place: Option<&str>| {
        let line = gtk::Box::builder().spacing(6).build();
        if let Some(color) = color {
            let dot = gtk::Box::builder().valign(gtk::Align::Center).css_classes(["omb-dot"]).build();
            dot.add_css_class(&format!("omb-account-{}", color as usize % ACCOUNT_COLORS.len()));
            line.append(&dot);
        }
        // An account: its name, and its address under it when the name is not the address.
        let names = gtk::Box::builder().orientation(gtk::Orientation::Vertical).hexpand(true).valign(gtk::Align::Center).build();
        names.append(&gtk::Label::builder().label(label.to_uppercase()).xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).tooltip_text(tooltip).build());
        if !tooltip.is_empty() && !tooltip.eq_ignore_ascii_case(label) {
            names.append(&gtk::Label::builder().label(tooltip).xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["omb-section-address"]).build());
        }
        line.append(&names);
        if let Some(place) = place {
            line.append(&gtk::Label::builder().label(place).css_classes(["omb-place"]).build());
        }
        let chevron = gtk::Image::builder().pixel_size(12).css_classes(["omb-chevron"]).build();
        line.append(&chevron);
        (gtk::ListBoxRow::builder().child(&line).css_classes(["omb-section"]).selectable(false).activatable(false).build(), chevron)
    };
    let (favorites, chevron) = heading("Favoris", "", None, None);
    sidebar.append(&favorites);
    places.push(None);
    let mut section = vec![];
    let unread: u32 = mailboxes.iter().filter(|m| matches!(m.role, Some(MailboxRole::Inbox))).map(|m| m.unread_count).sum();
    set_launcher_count(unread);
    if unread == 0 {
        withdraw_notifications();
    }
    for (icon, label, count, place) in [
        ("mail-unread-symbolic", "Boîte de réception", unread, Place::Unified),
        ("media-record-symbolic", "Non lus", unread, Place::Unread),
        ("starred-symbolic", "Importants", 0, Place::Flagged),
    ] {
        let row = row(icon, label, count, 0);
        if matches!(place, Place::Unified) {
            on_drop(&row, Destination::Inbox);
        }
        sidebar.append(&row);
        section.push(row);
        places.push(Some(place));
    }
    if !scheduled.is_empty() {
        let row = row("alarm-symbolic", "Envois programmés", scheduled.len() as u32, 0);
        row.set_selectable(false);
        let click = gtk::GestureClick::new();
        click.connect_released(move |_, _, _, _| scheduled_dialog(scheduled.clone()));
        row.add_controller(click);
        sidebar.append(&row);
        section.push(row);
        places.push(None);
    }
    collapsible(&favorites, &chevron, "favorites".into(), section);
    for account in &accounts {
        // Next to a server, where each account is kept.
        let router = client();
        let place = router.has_local().then(|| if router.owner(&account.id) == backends::Backend::Local { "CET ORDINATEUR" } else { "SERVEUR" });
        let (header, chevron) = heading(if account.display_name.is_empty() { &account.email } else { &account.display_name }, &account.email, Some(account.color), place);
        let id = account.id.clone();
        on_context_click(&header, move || {
            let menu = gio::Menu::new();
            menu.append_item(&menu_item("Relever le courrier", "win.sync-account", &id));
            menu.append_item(&menu_item("Nouveau dossier…", "win.new-folder", &id));
            menu.append(Some("Réglages des comptes…"), Some("win.preferences"));
            menu
        });
        sidebar.append(&header);
        places.push(None);
        let mut section = vec![];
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
            let row = row(icon, &mailbox.name, count, mailbox.depth);
            on_drop(&row, Destination::Mailbox { mailbox_id: mailbox.id.clone() });
            let (id, account_id) = (mailbox.id.clone(), mailbox.account_id.clone());
            on_context_click(&row, move || {
                let menu = gio::Menu::new();
                menu.append_item(&menu_item("Tout marquer comme lu", "win.mark-all-read", &id));
                menu.append_item(&menu_item("Charger les messages plus anciens", "win.load-older", &id));
                menu.append_item(&menu_item("Nouveau sous-dossier…", "win.new-subfolder", &id));
                menu.append_item(&menu_item("Relever le courrier", "win.sync-account", &account_id));
                menu
            });
            sidebar.append(&row);
            section.push(row);
            places.push(Some(Place::Mailbox(mailbox.clone())));
        }
        collapsible(&header, &chevron, account.id.clone(), section);
    }
    let current = ui.place.borrow().clone();
    let index = places.iter().position(|place| place.as_ref().is_some_and(|p| p.same(&current))).unwrap_or(1);
    *ui.places.borrow_mut() = places;
    *ui.accounts.borrow_mut() = accounts;
    *ui.mailboxes.borrow_mut() = mailboxes;
    ui.empty_page.set_description(ui.accounts.borrow().is_empty().then_some("Ajoutez un compte mail avec le bouton + ou depuis le menu."));
    sidebar.select_row(sidebar.row_at_index(index as i32).as_ref());
    if let Some((adjustment, value)) = scroll {
        glib::idle_add_local_once(move || adjustment.set_value(value));
    }
}

/// The scheduled sends, soonest first, each with "Annuler l'envoi".
fn scheduled_dialog(sends: Vec<ScheduledSend>) {
    let dialog = adw::Dialog::builder().title("Envois programmés").content_width(480).build();
    let group = adw::PreferencesGroup::new();
    for send in sends {
        let row = adw::ActionRow::builder()
            .title(send.subject.as_deref().filter(|s| !s.is_empty()).unwrap_or("(sans objet)"))
            .subtitle(format!("{} · à {}", reader::date(send.send_at, true), send.recipients.join(", ")))
            .build();
        let cancel = gtk::Button::builder().label("Annuler l'envoi").valign(gtk::Align::Center).css_classes(["destructive-action"]).build();
        let (id, line, list) = (send.id.clone(), row.clone(), group.clone());
        cancel.connect_clicked(move |_| {
            let (id, line, list) = (id.clone(), line.clone(), list.clone());
            glib::spawn_future_local(async move {
                match rpc::<bool>("cancelSend", json!([id])).await {
                    Ok(true) => {
                        list.remove(&line);
                        toast("Envoi annulé");
                        glib::spawn_future_local(refresh_sidebar());
                    }
                    Ok(false) => toast("Trop tard : le message est parti"),
                    Err(error) => toast(&error),
                }
            });
        });
        row.add_suffix(&cancel);
        group.add(&row);
    }
    let page = adw::PreferencesPage::new();
    page.add(&group);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&page));
    dialog.set_child(Some(&view));
    dialog.present(Some(&ui().window));
}

fn select_place(place: Place) {
    let ui = crate::ui();
    let (title, subtitle) = match &place {
        Place::Unified => ("Boîte de réception".to_owned(), "Tous les comptes".to_owned()),
        Place::Unread => ("Non lus".to_owned(), "Tous les comptes".to_owned()),
        Place::Flagged => ("Importants".to_owned(), "Tous les comptes".to_owned()),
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
    let top = gtk::Box::builder().spacing(6).build();
    let sender_name = reader::sender(&item.latest);
    // The name, then the address in the dimmed style, so two senders with the same name can be told apart.
    let address = item.latest.from.first().map(|from| from.email.as_str()).filter(|email| *email != sender_name).unwrap_or("");
    let sender_markup = if address.is_empty() {
        glib::markup_escape_text(&sender_name).to_string()
    } else {
        format!("{}  <span weight=\"normal\" size=\"small\" alpha=\"62%\">{}</span>", glib::markup_escape_text(&sender_name), glib::markup_escape_text(address))
    };
    top.append(&gtk::Label::builder().label(&sender_markup).use_markup(true).xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["omb-sender"]).build());
    if item.count > 1 {
        top.append(&gtk::Label::builder().label(item.count.to_string()).css_classes(["omb-date"]).build());
    }
    if item.attachment {
        top.append(&gtk::Image::builder().icon_name("mail-attachment-symbolic").pixel_size(14).css_classes(["dim-label"]).build());
    }
    if item.flagged {
        top.append(&gtk::Image::builder().icon_name("starred-symbolic").pixel_size(14).css_classes(["warning"]).build());
    }
    top.append(&gtk::Label::builder().label(reader::date(item.latest.received_at, false)).css_classes(["omb-date"]).build());
    let subject = gtk::Label::builder()
        .label(item.latest.subject.as_deref().filter(|s| !s.is_empty()).unwrap_or("(sans objet)"))
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .css_classes(["omb-subject"])
        .build();
    let preview = gtk::Label::builder()
        .label(item.latest.preview.as_deref().unwrap_or("").replace('\n', " "))
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .css_classes(["omb-preview"])
        .build();
    let text = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(1).hexpand(true).build();
    text.append(&top);
    text.append(&subject);
    text.append(&preview);
    // Like the web row: unread dot in the gutter, then the sender's avatar.
    let dot = gtk::Box::builder().valign(gtk::Align::Center).halign(gtk::Align::Center).width_request(9).build();
    if item.unread {
        dot.add_css_class("omb-unread-dot");
    }
    let content = gtk::Box::builder().spacing(10).margin_top(10).margin_bottom(10).build();
    let gutter = gtk::Box::builder().width_request(12).build();
    gutter.append(&dot);
    content.append(&gutter);
    let avatar = adw::Avatar::builder().size(40).text(&sender_name).show_initials(true).valign(gtk::Align::Start).build();
    if let Some(from) = item.latest.from.first() {
        avatars::attach(&avatar, &from.email);
    }
    content.append(&avatar);
    content.append(&text);
    if item.unread {
        content.add_css_class("omb-unread");
    }
    content
}

fn redraw_row(index: usize) {
    let ui = crate::ui();
    let item = ui.items.borrow().get(index).cloned();
    if let (Some(item), Some(row)) = (item, ui.list.row_at_index(index as i32)) {
        row.set_child(Some(&thread_content(&item)));
    }
}

/// Replaces (or extends) the list, keeping the selection.
fn set_items(items: Vec<Item>, append: bool) {
    let ui = crate::ui();
    let selected: HashSet<String> = selected_items().into_iter().map(|item| item.key).collect();
    // What a row shows: unchanged rows are kept (no flicker, no avatar reload during a sync).
    let looks = |item: &Item| (item.key.clone(), item.latest.id.clone(), item.count, item.unread, item.flagged, item.attachment);
    let mut kept: HashMap<_, gtk::ListBoxRow> = HashMap::new();
    if !append {
        let old = ui.items.borrow();
        if old.len() == items.len() && old.iter().zip(&items).all(|(a, b)| looks(a) == looks(b)) {
            return;
        }
        ui.rebuilding.set(true);
        let mut index = 0;
        while let Some(row) = ui.list.row_at_index(0) {
            if let Some(item) = old.get(index) {
                kept.insert(looks(item), row.clone());
            }
            index += 1;
            ui.list.remove(&row);
        }
    }
    ui.rebuilding.set(true);
    if !append {
        ui.items.borrow_mut().clear();
    }
    for item in items {
        let row = kept.remove(&looks(&item)).unwrap_or_else(|| gtk::ListBoxRow::builder().child(&thread_content(&item)).build());
        ui.list.append(&row);
        let reselect = selected.contains(&item.key);
        ui.items.borrow_mut().push(item);
        if reselect {
            ui.list.select_row(Some(&row));
        }
    }
    ui.rebuilding.set(false);
    selection_changed();
}

fn scope() -> ThreadScope {
    match &*ui().place.borrow() {
        Place::Mailbox(mailbox) => ThreadScope::Mailbox { mailbox_id: mailbox.id.clone() },
        _ => ThreadScope::Unified,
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
    if reset {
        ui.list.set_placeholder(Some(&loading_page("Chargement des messages…")));
    }
    let generation = ui.generation.get();
    let category = if ui.place.borrow().categorized() { ui.category.get() } else { None };
    let args = json!([scope(), ui.place.borrow().filter(), category, *ui.cursor.borrow(), 50]);
    glib::spawn_future_local(async move {
        let page = rpc::<ThreadPage>("listThreads", args).await;
        let ui = crate::ui();
        if ui.generation.get() != generation {
            return;
        }
        ui.loading.set(false);
        let empty = if page.is_ok() { "Aucun message" } else { "Messages indisponibles pour l'instant" };
        ui.list.set_placeholder(Some(&adw::StatusPage::builder().icon_name("mail-read-symbolic").title(empty).build()));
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
    let args = json!([scope(), ui.place.borrow().filter(), category, null, limit]);
    glib::spawn_future_local(async move {
        let Ok(page) = rpc::<ThreadPage>("listThreads", args).await else { return };
        let ui = crate::ui();
        if ui.generation.get() != generation {
            return;
        }
        ui.loading.set(false);
        ui.exhausted.set(page.next_cursor.is_none());
        *ui.cursor.borrow_mut() = page.next_cursor;
        let mut items: Vec<Item> = page.threads.into_iter().map(Item::from).collect();
        if matches!(*ui.place.borrow(), Place::Unread) {
            // A mail read here stays, as read, until the view is left: it would otherwise vanish
            // from under the pointer while being read. (Archived and deleted ones left `ui.items` already.)
            let shown = ui.items.borrow().clone();
            for (index, mut item) in shown.into_iter().enumerate() {
                if !items.iter().any(|other| other.key == item.key) {
                    item.unread = false;
                    items.insert(index.min(items.len()), item);
                }
            }
        }
        set_items(items, false);
    });
}

fn search_changed() {
    let ui = crate::ui();
    let query = ui.search.text().to_string();
    ui.search_scope.set_visible(!query.is_empty());
    if query.trim().is_empty() {
        load_threads(true);
        return;
    }
    ui.generation.set(ui.generation.get() + 1);
    let generation = ui.generation.get();
    ui.exhausted.set(true);
    // Everywhere (no mailbox ids), or the current folder (favorites: every inbox).
    let mailbox_ids: Vec<String> = match &*ui.place.borrow() {
        _ if ui.search_all.get() => vec![],
        Place::Mailbox(mailbox) => vec![mailbox.id.clone()],
        _ => ui.mailboxes.borrow().iter().filter(|m| matches!(m.role, Some(MailboxRole::Inbox))).map(|m| m.id.clone()).collect(),
    };
    glib::spawn_future_local(async move {
        let hits = rpc::<Vec<SearchHit>>("search", json!([query, 100, mailbox_ids])).await;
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

fn open_thread(index: usize) {
    let ui = crate::ui();
    let Some(item) = ui.items.borrow().get(index).cloned() else { return };
    if ui.open.borrow().as_ref().is_some_and(|open| open.item.key == item.key) {
        return;
    }
    *ui.open.borrow_mut() = Some(Open { item: item.clone(), messages: vec![] });
    ui.reader_stack.set_visible_child_name("loading");
    if item.unread {
        act("setThreadKeywords", json!([item.mailbox_id, item.thread_id, [Keyword::Seen], []]));
        ui.items.borrow_mut()[index].unread = false;
        redraw_row(index);
    }
    glib::spawn_future_local(load_messages(item));
}

/// Fetches the thread's messages and bodies (in parallel) and shows them.
async fn load_messages(item: Item) {
    let emails = match rpc::<Vec<EmailSummary>>("threadEmails", json!([item.thread_id, item.mailbox_id])).await {
        Ok(emails) => emails,
        Err(error) => {
            let ui = crate::ui();
            if ui.open.borrow().as_ref().is_some_and(|open| open.item.key == item.key && open.messages.is_empty()) {
                ui.empty_page.set_title("Impossible d'ouvrir ce message");
                ui.empty_page.set_description(Some(&error));
                ui.reader_stack.set_visible_child_name("empty");
            }
            return;
        }
    };
    let unchanged = ui().open.borrow().as_ref().is_some_and(|open| {
        open.item.key == item.key && !open.messages.is_empty() && open.messages.iter().map(|(e, _)| &e.id).eq(emails.iter().map(|e| &e.id))
    });
    if unchanged {
        return;
    }
    let messages = with_bodies(emails).await;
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

/// The bodies, fetched in parallel, and whether their sender's list was left.
async fn with_bodies(emails: Vec<EmailSummary>) -> Messages {
    let pending: Vec<_> = emails
        .iter()
        .map(|email| {
            let (client, id) = (client(), email.id.clone());
            gio::spawn_blocking(move || {
                let body = client.call::<RenderedBody>("body", json!([id]));
                let status = client.call::<Option<UnsubscribeStatus>>("unsubscribeStatus", json!([id])).ok().flatten();
                (body, status)
            })
        })
        .collect();
    let mut messages = vec![];
    for (email, pending) in emails.into_iter().zip(pending) {
        let (body, status) = pending.await.unwrap_or_else(|_| (Err(String::new()), None));
        let ui = ui();
        let mut unsubscribed = ui.unsubscribed.borrow_mut();
        match status {
            Some(status) => unsubscribed.insert(email.id.clone(), status),
            None => unsubscribed.remove(&email.id),
        };
        messages.push((email, body.ok()));
    }
    messages
}

/// "Se désabonner" in the reader: the list is left, its later mail goes to Junk.
fn unsubscribe(email_id: String) {
    toast("Désabonnement…");
    glib::spawn_future_local(async move {
        match rpc::<UnsubscribeOutcome>("unsubscribe", json!([email_id])).await {
            Ok(UnsubscribeOutcome::Done) => toast("Désabonné et expéditeur bloqué (Réglages › Expéditeurs bloqués)"),
            Ok(UnsubscribeOutcome::OpenInBrowser { url }) => {
                api::open_externally(&url);
                toast("Terminez le désabonnement dans le navigateur ; les prochains mails iront dans Indésirable");
            }
            Err(error) => toast(&format!("Désabonnement impossible : {error}")),
        }
        refresh_open_thread();
    });
}

/// "Annuler": the sender reaches the inbox again, and this thread goes back there from Junk.
fn keep_sender(email_id: String) {
    glib::spawn_future_local(async move {
        if let Err(error) = rpc::<()>("cancelUnsubscribe", json!([email_id])).await {
            toast(&error);
            return;
        }
        let ui = crate::ui();
        let in_junk = ui.open.borrow().as_ref().is_some_and(|open| {
            ui.mailboxes.borrow().iter().any(|m| m.id == open.item.mailbox_id && matches!(m.role, Some(MailboxRole::Junk)))
        });
        if in_junk {
            move_selected(Destination::Inbox);
            toast("Remis dans la boîte de réception ; ses mails y arriveront à nouveau");
        } else {
            toast("Ses mails arriveront à nouveau dans la boîte de réception");
            refresh_open_thread();
        }
    });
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
    let html = reader::page(&subject, &open.messages, &ui.remote_allowed.borrow(), &ui.unsubscribed.borrow(), adw::StyleManager::default().is_dark());
    ui.reader.load_html(&html, None);
    ui.reader_stack.set_visible_child_name("thread");
}

fn link_clicked(uri: String) {
    if let Some(email_id) = uri.strip_prefix("omb://unsubscribe/") {
        unsubscribe(email_id.to_owned());
    } else if let Some(email_id) = uri.strip_prefix("omb://keep-sender/") {
        keep_sender(email_id.to_owned());
    } else if let Some(email_id) = uri.strip_prefix("omb://remote/") {
        ui().remote_allowed.borrow_mut().insert(email_id.to_owned());
        render();
    } else if let Some((domain_wide, email_id)) =
        uri.strip_prefix("omb://trust-sender/").map(|id| (false, id)).or_else(|| uri.strip_prefix("omb://trust-domain/").map(|id| (true, id)))
    {
        let address = ui().open.borrow().as_ref().and_then(|open| {
            open.messages.iter().find(|(email, _)| email.id == email_id).and_then(|(email, _)| email.from.first().map(|a| a.email.clone()))
        });
        let Some(address) = address else { return };
        let entry = if domain_wide { format!("@{}", address.rsplit_once('@').map(|(_, d)| d).unwrap_or(&address)) } else { address };
        crate::settings::trust_images(&entry);
        toast(&format!("Images toujours affichées pour {}", entry.trim_start_matches('@')));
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

/// Archive, trash, junk or a folder, for the whole selection; the next message gets selected.
fn move_selected(destination: Destination) {
    let ui = crate::ui();
    let mut targets = selected_items();
    if let Destination::Mailbox { mailbox_id } = &destination {
        let account = ui.mailboxes.borrow().iter().find(|m| &m.id == mailbox_id).map(|m| m.account_id.clone());
        let count = targets.len();
        targets.retain(|item| Some(&item.latest.account_id) == account.as_ref());
        if targets.len() < count {
            toast("Les messages ne peuvent pas changer de compte");
        }
        targets.retain(|item| &item.mailbox_id != mailbox_id);
    }
    if targets.is_empty() {
        return;
    }
    // In the Trash (or an account without one), deleting is for good: ask first, like the phone.
    let mailboxes = ui.mailboxes.borrow().clone();
    let for_good = matches!(destination, Destination::Trash)
        && targets.iter().any(|item| {
            let role = |mailbox: &Mailbox| mailbox.role.clone();
            let here = mailboxes.iter().find(|m| m.id == item.mailbox_id);
            matches!(here.and_then(role), Some(MailboxRole::Trash))
                || !mailboxes.iter().any(|m| m.account_id == item.latest.account_id && matches!(m.role, Some(MailboxRole::Trash)))
        });
    if for_good {
        glib::spawn_future_local(async move {
            let count = targets.len();
            let confirm = adw::AlertDialog::new(
                Some(if count == 1 { "Supprimer définitivement ?".to_owned() } else { format!("Supprimer définitivement {count} conversations ?") }.as_str()),
                Some("Elles seront effacées de la boîte mail elle-même. Impossible de revenir en arrière."),
            );
            confirm.add_response("cancel", "Annuler");
            confirm.add_response("delete", "Supprimer définitivement");
            confirm.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
            confirm.set_close_response("cancel");
            if confirm.choose_future(Some(&crate::ui().window)).await == "delete" {
                remove_and_move(targets, destination, false);
            }
        });
        return;
    }
    remove_and_move(targets, destination, true);
}

/// How long a move waits in the queue, so "Annuler" costs nothing (the phone's 5 s).
const UNDO_HOLD_MS: u64 = 5000;

/// Takes the threads out of the list, moves them, and offers to undo (`undoable`).
fn remove_and_move(targets: Vec<Item>, destination: Destination, undoable: bool) {
    let ui = crate::ui();
    let Some(first) = ui.list.selected_rows().iter().map(|row| row.index()).min() else { return };
    ui.rebuilding.set(true);
    for item in &targets {
        let index = ui.items.borrow().iter().position(|i| i.key == item.key);
        if let Some(index) = index {
            ui.items.borrow_mut().remove(index);
            if let Some(row) = ui.list.row_at_index(index as i32) {
                ui.list.remove(&row);
            }
        }
    }
    ui.rebuilding.set(false);
    let next = ui.list.row_at_index(first).or_else(|| ui.list.row_at_index(first - 1));
    select_only(next.as_ref());
    selection_changed();
    let label = match &destination {
        Destination::Trash => "Mis à la corbeille",
        Destination::Archive => "Archivé",
        Destination::Junk => "Placé dans Indésirable",
        Destination::Inbox => "Remis dans la boîte de réception",
        _ => "Déplacé",
    };
    glib::spawn_future_local(async move {
        let hold = if undoable { UNDO_HOLD_MS } else { 0 };
        let mut moves = vec![];
        for item in &targets {
            match rpc::<Relocation>("moveThread", json!([item.mailbox_id, item.thread_id, destination, hold])).await {
                Ok(relocation) if relocation.target_mailbox_id.is_some() && !relocation.email_ids.is_empty() => {
                    moves.push((relocation, item.mailbox_id.clone()));
                }
                Ok(_) => {}
                Err(error) => {
                    toast(&error);
                    refresh_threads();
                }
            }
        }
        if !undoable || moves.is_empty() {
            return;
        }
        let toast = adw::Toast::builder().title(label).button_label("Annuler").timeout((UNDO_HOLD_MS / 1000) as u32).build();
        toast.connect_button_clicked(move |_| {
            let moves = moves.clone();
            glib::spawn_future_local(async move {
                for (relocation, source) in moves {
                    let back = json!([relocation.email_ids, relocation.target_mailbox_id, Destination::Mailbox { mailbox_id: source }, 0]);
                    if let Err(error) = rpc::<Relocation>("moveEmails", back).await {
                        crate::toast(&error);
                    }
                }
                refresh_threads();
            });
        });
        crate::show_toast(&crate::ui().toasts, toast);
    });
}

/// Adds or removes a keyword on every selected thread.
fn set_keyword(targets: &[Item], keyword: Keyword, add: bool, update: impl Fn(&mut Item)) {
    let ui = crate::ui();
    let (added, removed) = if add { (vec![keyword], vec![]) } else { (vec![], vec![keyword]) };
    for item in targets {
        act("setThreadKeywords", json!([item.mailbox_id, item.thread_id, added, removed]));
        let index = ui.items.borrow().iter().position(|i| i.key == item.key);
        if let Some(index) = index {
            update(&mut ui.items.borrow_mut()[index]);
            redraw_row(index);
        }
    }
    update_actions();
}

fn toggle_flag() {
    let targets = selected_items();
    let flagged = !targets.iter().all(|item| item.flagged);
    set_keyword(&targets, Keyword::Flagged, flagged, |item| item.flagged = flagged);
}

/// Unread if all are read, else read.
fn toggle_unread() {
    let targets = selected_items();
    let unread = targets.iter().all(|item| !item.unread);
    set_keyword(&targets, Keyword::Seen, !unread, |item| item.unread = unread);
}

// ponytail: one RPC per thread and the first 500 unread threads; a core "mark mailbox read" if folders get bigger.
fn mark_all_read(mailbox_id: String) {
    glib::spawn_future_local(async move {
        let args = json!([ThreadScope::Mailbox { mailbox_id }, ThreadFilter { unread: true, ..ThreadFilter::default() }, null, null, 500]);
        match rpc::<ThreadPage>("listThreads", args).await {
            Ok(page) => {
                for thread in page.threads {
                    act("setThreadKeywords", json!([thread.mailbox_id, thread.thread_id, [Keyword::Seen], []]));
                }
            }
            Err(error) => toast(&error),
        }
    });
}

/// The first selected thread in a window of its own (double-click, Enter, Ctrl+O).
fn open_window() {
    let Some(item) = selected_items().into_iter().next() else { return };
    let ui = crate::ui();
    let subject = item.latest.subject.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "(sans objet)".into());
    let window = adw::Window::builder().application(&ui.app).title(&subject).default_width(860).default_height(760).build();
    let messages: Rc<RefCell<Messages>> = Rc::default();
    let header = adw::HeaderBar::new();
    for (icon, tooltip, kind) in [
        ("mail-reply-sender-symbolic", "Répondre", compose::Kind::Reply),
        ("mail-reply-all-symbolic", "Répondre à tous", compose::Kind::ReplyAll),
        ("mail-forward-symbolic", "Transférer", compose::Kind::Forward),
    ] {
        let button = gtk::Button::builder().icon_name(icon).tooltip_text(tooltip).build();
        let (window, messages) = (window.clone(), messages.clone());
        button.connect_clicked(move |_| {
            if let Some(source) = messages.borrow().last().cloned() {
                compose::open(&window, &crate::ui().accounts.borrow(), kind, Some(source), "");
            }
        });
        header.pack_start(&button);
    }
    let view = reader::webview(link_clicked);
    let content = adw::ToolbarView::new();
    content.add_top_bar(&header);
    content.set_content(Some(&view));
    window.set_content(Some(&content));
    window.present();
    glib::spawn_future_local(async move {
        let Ok(emails) = rpc::<Vec<EmailSummary>>("threadEmails", json!([item.thread_id, item.mailbox_id])).await else { return };
        *messages.borrow_mut() = with_bodies(emails).await;
        // ponytail: "show remote images" here applies to the main reader's set and needs a reopen.
        let html = reader::page(&subject, &messages.borrow(), &crate::ui().remote_allowed.borrow(), &crate::ui().unsubscribed.borrow(), adw::StyleManager::default().is_dark());
        view.load_html(&html, None);
    });
}
