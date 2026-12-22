//! The settings window: categories on the left (as the web app's settings), their page on the
//! right. Pages are `adw::PreferencesPage`s; their name, title and icon make the sidebar.

use adw::prelude::*;
use gtk::{gio, glib};
use serde_json::{Value, json};

use crate::api::{self, Settings};
use crate::backends::Backend;
use crate::dialogs::host;
use crate::{client, rpc, toast, ui};

/// The window's preferences (the web app's Notifications, Reading and Appearance settings).
#[derive(serde::Serialize, serde::Deserialize, Clone)]
#[serde(default)]
pub struct Prefs {
    pub notifications: bool,
    /// Accounts whose new mail is not announced.
    pub silenced: Vec<String>,
    pub remote_images: bool,
    /// Addresses ("eve@x.fr") and domains ("@x.fr", which covers its subdomains) whose images always load.
    pub trusted_images: Vec<String>,
    pub contact_pictures: bool,
    /// "system", "light" or "dark".
    pub theme: String,
}

impl Default for Prefs {
    fn default() -> Prefs {
        Prefs { notifications: true, silenced: vec![], remote_images: false, trusted_images: vec![], contact_pictures: true, theme: "system".into() }
    }
}

fn prefs_path() -> std::path::PathBuf {
    api::settings_path().with_file_name("preferences.json")
}

thread_local! {
    static PREFS: std::cell::RefCell<Prefs> = std::cell::RefCell::new(
        std::fs::read(prefs_path()).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default(),
    );
}

pub fn prefs() -> Prefs {
    PREFS.with(|prefs| prefs.borrow().clone())
}

/// Whether this sender's remote images load without asking.
pub fn images_trusted(address: &str) -> bool {
    let prefs = prefs();
    prefs.remote_images || trusted(&prefs.trusted_images, address)
}

fn trusted(entries: &[String], address: &str) -> bool {
    let address = address.to_lowercase();
    let domain = address.rsplit_once('@').map(|(_, domain)| domain).unwrap_or("");
    entries.iter().any(|entry| match entry.strip_prefix('@') {
        Some(trusted) => !domain.is_empty() && (domain == trusted || domain.ends_with(&format!(".{trusted}"))),
        None => *entry == address,
    })
}

/// Always loads the images of `entry`: an address, or "@domain".
pub fn trust_images(entry: &str) {
    let entry = entry.to_lowercase();
    set_prefs(|prefs| {
        if !prefs.trusted_images.contains(&entry) {
            prefs.trusted_images.push(entry);
        }
    });
}

/// Changes and saves the preferences.
fn set_prefs(change: impl FnOnce(&mut Prefs)) {
    PREFS.with(|prefs| {
        let mut prefs = prefs.borrow_mut();
        change(&mut prefs);
        let path = prefs_path();
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        let _ = std::fs::write(path, serde_json::to_vec_pretty(&*prefs).unwrap());
    });
}

pub fn apply_theme() {
    adw::StyleManager::default().set_color_scheme(match prefs().theme.as_str() {
        "light" => adw::ColorScheme::ForceLight,
        "dark" => adw::ColorScheme::ForceDark,
        _ => adw::ColorScheme::Default,
    });
}

fn switch(title: &str, subtitle: &str, active: bool, change: impl Fn(&mut Prefs, bool) + 'static) -> adw::SwitchRow {
    let row = adw::SwitchRow::builder().title(title).active(active).build();
    if !subtitle.is_empty() {
        row.set_subtitle(subtitle);
    }
    row.connect_active_notify(move |row| {
        let active = row.is_active();
        set_prefs(|prefs| change(prefs, active));
    });
    row
}

pub fn notifications_page() -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder().name("notifications").title("Notifications").icon_name("preferences-system-notifications-symbolic").build();
    let prefs = prefs();
    let main = adw::PreferencesGroup::builder().description("Une notification à chaque nouveau mail, vérifié toutes les minutes.").build();
    let all = switch("Notifier les nouveaux mails", "", prefs.notifications, |prefs, on| prefs.notifications = on);
    main.add(&all);
    page.add(&main);
    let accounts = ui().accounts.borrow().clone();
    if accounts.len() > 1 {
        let group = adw::PreferencesGroup::builder().title("Comptes").build();
        for account in accounts {
            let name = if account.display_name.is_empty() { account.email.clone() } else { account.display_name.clone() };
            let id = account.id.clone();
            let row = switch(&name, &account.email, !prefs.silenced.contains(&id), move |prefs, on| {
                prefs.silenced.retain(|silenced| silenced != &id);
                if !on {
                    prefs.silenced.push(id.clone());
                }
            });
            group.add(&row);
        }
        all.bind_property("active", &group, "sensitive").sync_create().build();
        page.add(&group);
    }
    page
}

pub fn reading_page() -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder().name("reading").title("Lecture").icon_name("mail-read-symbolic").build();
    let prefs = prefs();
    let images = adw::PreferencesGroup::builder()
        .description("Les images à distance peuvent indiquer à l'expéditeur que vous avez ouvert son mail. Sans cette option, un bouton les affiche mail par mail.")
        .build();
    images.add(&switch("Charger les images à distance", "", prefs.remote_images, |prefs, on| prefs.remote_images = on));
    page.add(&images);
    let trusted = adw::PreferencesGroup::builder()
        .title("Images toujours affichées")
        .description("Les expéditeurs et domaines choisis depuis le bandeau « Images distantes bloquées ».")
        .build();
    if prefs.trusted_images.is_empty() {
        trusted.add(&adw::ActionRow::builder().title("Aucun pour l'instant").build());
    }
    for entry in prefs.trusted_images {
        let title = match entry.strip_prefix('@') {
            Some(domain) => format!("Tout le domaine {domain}"),
            None => entry.clone(),
        };
        let row = adw::ActionRow::builder().title(glib::markup_escape_text(&title).as_str()).build();
        let remove = gtk::Button::builder().label("Retirer").valign(gtk::Align::Center).build();
        let (group, line) = (trusted.clone(), row.clone());
        remove.connect_clicked(move |_| {
            set_prefs(|prefs| prefs.trusted_images.retain(|other| *other != entry));
            group.remove(&line);
        });
        row.add_suffix(&remove);
        trusted.add(&row);
    }
    page.add(&trusted);
    let pictures = adw::PreferencesGroup::builder().description("Le logo ou la photo de l'expéditeur, quand il en publie un ; sinon ses initiales.").build();
    pictures.add(&switch("Photos des contacts", "", prefs.contact_pictures, |prefs, on| prefs.contact_pictures = on));
    page.add(&pictures);
    page
}

/// The senders whose list the user left: their mail goes to Junk until let back here.
pub fn blocked_page() -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder().name("blocked").title("Expéditeurs bloqués").icon_name("action-unavailable-symbolic").build();
    let group = adw::PreferencesGroup::builder()
        .description("Quand vous vous désabonnez d'une liste, son expéditeur est bloqué : ses prochains mails vont dans Indésirable.")
        .build();
    page.add(&group);
    let accounts = ui().accounts.borrow().clone();
    let group_ = group.clone();
    glib::spawn_future_local(async move {
        let senders = rpc::<Vec<mail_ffi::BlockedSender>>("blockedSenders", json!([])).await.unwrap_or_default();
        if senders.is_empty() {
            group_.add(&adw::ActionRow::builder().title("Aucun expéditeur bloqué").build());
        }
        for sender in senders {
            let account = accounts.iter().find(|account| account.id == sender.account_id).map(|account| account.email.clone()).unwrap_or_default();
            let since = glib::DateTime::from_unix_local((sender.since / 1000.0) as i64)
                .and_then(|date| date.format("%d/%m/%Y"))
                .map(|date| date.to_string())
                .unwrap_or_default();
            let row = adw::ActionRow::builder().title(&sender.email).subtitle(format!("Depuis le {since} · {account}")).build();
            let unblock = gtk::Button::builder().label("Débloquer").valign(gtk::Align::Center).build();
            let (group, row_) = (group_.clone(), row.clone());
            unblock.connect_clicked(move |button| {
                button.set_sensitive(false);
                let (group, row, sender) = (group.clone(), row_.clone(), sender.clone());
                glib::spawn_future_local(async move {
                    match rpc::<Value>("unblockSender", json!([sender.account_id, sender.email])).await {
                        Ok(_) => {
                            group.remove(&row);
                            toast(&format!("{} débloqué", sender.email));
                        }
                        Err(error) => toast(&error),
                    }
                });
            });
            row.add_suffix(&unblock);
            group_.add(&row);
        }
    });
    page
}

pub fn appearance_page() -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder().name("appearance").title("Apparence").icon_name("applications-graphics-symbolic").build();
    let group = adw::PreferencesGroup::new();
    const THEMES: [(&str, &str); 3] = [("system", "Comme le système"), ("light", "Clair"), ("dark", "Sombre")];
    let theme = adw::ComboRow::builder()
        .title("Thème")
        .model(&gtk::StringList::new(&THEMES.map(|(_, label)| label)))
        .selected(THEMES.iter().position(|(key, _)| *key == prefs().theme).unwrap_or(0) as u32)
        .build();
    theme.connect_selected_notify(|row| {
        let key = THEMES.get(row.selected() as usize).map_or("system", |(key, _)| *key);
        set_prefs(|prefs| prefs.theme = key.into());
        apply_theme();
    });
    group.add(&theme);
    page.add(&group);
    page
}

/// Asks a name, then makes the folder in `account_id`, under `parent` or at the top.
pub fn new_folder(account_id: String, parent: Option<String>) {
    glib::spawn_future_local(async move {
        let ui = ui();
        let dialog = adw::AlertDialog::new(Some(if parent.is_some() { "Nouveau sous-dossier" } else { "Nouveau dossier" }), None);
        let name = gtk::Entry::builder().placeholder_text("Nom du dossier").activates_default(true).build();
        dialog.set_extra_child(Some(&name));
        dialog.add_response("cancel", "Annuler");
        dialog.add_response("create", "Créer");
        dialog.set_response_appearance("create", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("create"));
        dialog.set_close_response("cancel");
        name.grab_focus();
        if dialog.choose_future(Some(&ui.window)).await != "create" {
            return;
        }
        let name = name.text().trim().to_owned();
        if name.is_empty() {
            return;
        }
        match rpc::<Value>("createFolder", json!([account_id, name, parent])).await {
            Ok(_) => {
                toast(&format!("Dossier « {name} » créé"));
                crate::refresh_sidebar().await;
            }
            Err(error) => toast(&format!("Impossible de créer le dossier : {error}")),
        }
    });
}

thread_local! {
    /// The settings window while it is open, and its toasts.
    static OPEN: std::cell::RefCell<Option<(glib::WeakRef<adw::Window>, glib::WeakRef<adw::ToastOverlay>)>> = const { std::cell::RefCell::new(None) };
}

/// Closes the settings window, if open (it is built again with fresh data).
pub fn close_open() {
    if let Some(window) = OPEN.with(|open| open.borrow_mut().take()).and_then(|(window, _)| window.upgrade()) {
        window.close();
    }
}

/// The settings window, while open.
pub fn window() -> Option<adw::Window> {
    OPEN.with(|open| open.borrow().as_ref().and_then(|(window, _)| window.upgrade())).filter(|w| w.is_visible())
}

/// Where toasts go while the settings window is open and focused.
pub fn toasts() -> Option<adw::ToastOverlay> {
    OPEN.with(|open| {
        let open = open.borrow();
        let (window, toasts) = open.as_ref()?;
        window.upgrade().filter(|w| w.is_visible() && w.is_active())?;
        toasts.upgrade()
    })
}

/// Puts `pages` in `dialog`, the one named `show` open (the first when unknown).
pub fn assemble(dialog: &adw::Window, pages: Vec<adw::PreferencesPage>, show: &str) {
    let stack = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).build();
    let list = gtk::ListBox::builder().css_classes(["navigation-sidebar"]).build();
    let content_page = adw::NavigationPage::builder().title("Réglages").build();
    for page in &pages {
        let name = page.name().map(|n| n.to_string()).unwrap_or_else(|| page.title().to_string());
        stack.add_named(page, Some(&name));
        let line = gtk::Box::builder().spacing(12).margin_top(8).margin_bottom(8).margin_start(6).build();
        line.append(&gtk::Image::from_icon_name(page.icon_name().as_deref().unwrap_or("emblem-system-symbolic")));
        line.append(&gtk::Label::builder().label(page.title()).xalign(0.0).build());
        let row = gtk::ListBoxRow::builder().child(&line).name(&name).build();
        list.append(&row);
    }
    let split = adw::NavigationSplitView::builder().min_sidebar_width(200.0).max_sidebar_width(240.0).build();
    {
        let (stack, content_page, split, pages) = (stack.clone(), content_page.clone(), split.clone(), pages.clone());
        list.connect_row_selected(move |_, row| {
            let Some(row) = row else { return };
            let name = row.widget_name();
            stack.set_visible_child_name(&name);
            if let Some(page) = pages.get(row.index() as usize) {
                content_page.set_title(&page.title());
            }
            split.set_show_content(true);
        });
    }
    let sidebar_view = adw::ToolbarView::new();
    sidebar_view.add_top_bar(&adw::HeaderBar::builder().show_end_title_buttons(false).build());
    sidebar_view.set_content(Some(&gtk::ScrolledWindow::builder().child(&list).hscrollbar_policy(gtk::PolicyType::Never).build()));
    split.set_sidebar(Some(&adw::NavigationPage::builder().title("Réglages").child(&sidebar_view).build()));
    let content_view = adw::ToolbarView::new();
    content_view.add_top_bar(&adw::HeaderBar::new());
    content_view.set_content(Some(&stack));
    content_page.set_child(Some(&content_view));
    split.set_content(Some(&content_page));
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&split));
    dialog.set_content(Some(&toasts));
    OPEN.with(|open| *open.borrow_mut() = Some((dialog.downgrade(), toasts.downgrade())));
    let index = pages.iter().position(|page| page.name().as_deref() == Some(show)).unwrap_or(0);
    list.select_row(list.row_at_index(index as i32).as_ref());
}

/// A small pill saying where an account is kept.
pub fn place_pill(account_id: &str) -> gtk::Label {
    let router = client();
    let here = !router.is_remote() || router.owner(account_id) == Backend::Local;
    gtk::Label::builder()
        .label(if here { "Cet ordinateur" } else { "Serveur" })
        .valign(gtk::Align::Center)
        .css_classes(["omb-pill", if here { "omb-pill-local" } else { "omb-pill-server" }])
        .build()
}

fn status_dot(connected: bool) -> gtk::Widget {
    gtk::Box::builder()
        .valign(gtk::Align::Center)
        .css_classes(["omb-status", if connected { "omb-status-on" } else { "omb-status-off" }])
        .build()
        .upcast()
}

pub(crate) fn button(label: &str, style: Option<&str>, action: &'static str, dialog: &adw::Window) -> gtk::Button {
    let button = gtk::Button::builder().label(label).valign(gtk::Align::Center).build();
    if let Some(style) = style {
        button.add_css_class(style);
    }
    let dialog = dialog.clone();
    button.connect_clicked(move |_| {
        dialog.close();
        let _ = WidgetExt::activate_action(&ui().window, action, None);
    });
    button
}

/// Where the mail is: the Open Mailbox server (address, who is signed in, how), and this computer.
pub fn servers_page(dialog: &adw::Window) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder().name("servers").title("Serveurs").icon_name("network-server-symbolic").build();
    let router = client();
    let settings = Settings::without_secrets().unwrap_or_default();
    let server = adw::PreferencesGroup::builder()
        .title("Serveur Open Mailbox")
        .description("Vos comptes et vos mails restent sur le serveur, les mêmes dans la version web et sur vos autres appareils.")
        .build();
    match settings.server.as_deref().filter(|_| router.is_remote()) {
        Some(address) => {
            let row = adw::ActionRow::builder().title(host(address)).subtitle("Connecté").build();
            row.add_prefix(&status_dot(true));
            server.add(&row);
            let identity = adw::ActionRow::builder()
                .title("Connecté en tant que")
                .subtitle(router.primary.identity().unwrap_or_else(|| "Utilisateur du serveur".into()))
                .build();
            server.add(&identity);
            let method = adw::ActionRow::builder()
                .title("Connexion")
                .subtitle(if router.primary.is_oidc() { "Fournisseur d'identité (navigateur)" } else { "Nom d'utilisateur et mot de passe du serveur" })
                .build();
            server.add(&method);
            // The server's own name and its sign-in provider, once known.
            let address = address.to_owned();
            let (row, method) = (row.clone(), method.clone());
            glib::spawn_future_local(async move {
                if let Ok(Ok(info)) = gio::spawn_blocking(move || api::server_info(&address)).await {
                    if !info.name.is_empty() {
                        row.set_subtitle(&format!("Connecté · {} · version {}", info.name, info.server_version));
                    }
                    if let Some((issuer, _)) = info.oidc.filter(|_| method.subtitle().is_some_and(|s| s.starts_with("Fournisseur"))) {
                        method.set_subtitle(&format!("Fournisseur d'identité {}", host(&issuer)));
                    }
                }
            });
            let actions = adw::ActionRow::builder().title("Changer de serveur ou d'identifiant").build();
            actions.add_suffix(&button("Changer…", None, "win.mode", dialog));
            server.add(&actions);
            let logout = adw::ActionRow::builder().title("Se déconnecter du serveur").subtitle("Les mails restent sur le serveur").build();
            logout.add_suffix(&button("Se déconnecter", Some("destructive-action"), "win.logout", dialog));
            server.add(&logout);
        }
        None => {
            let row = adw::ActionRow::builder().title("Non connecté").subtitle("Vos mails sont seulement sur cet ordinateur").build();
            row.add_prefix(&status_dot(false));
            row.add_suffix(&button("Se connecter…", Some("suggested-action"), "win.mode", dialog));
            server.add(&row);
        }
    }
    page.add(&server);
    page.add(&client_cert_group(dialog));
    let local = adw::PreferencesGroup::builder().title("Cet ordinateur").build();
    let here = !router.is_remote() || router.has_local();
    let count = ui().accounts.borrow().iter().filter(|a| !router.is_remote() || router.owner(&a.id) == Backend::Local).count();
    let row = adw::ActionRow::builder()
        .title("Comptes gardés sur cet ordinateur")
        .subtitle(if here { format!("{count} compte(s), à côté de ceux du serveur") } else { "Aucun : ajoutez un compte et choisissez « Sur cet ordinateur »".into() })
        .build();
    if !router.is_remote() {
        row.set_subtitle(&format!("{count} compte(s)"));
    }
    row.add_prefix(&status_dot(here));
    local.add(&row);
    page.add(&local);
    page
}

/// The mTLS certificate this computer shows the server (`api::client_cert_path`).
fn client_cert_group(dialog: &adw::Window) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title("Certificat client")
        .description("Présenté au serveur : son pare-feu ne demande alors pas de vérification anti-robot, même hors de chez vous. Fichier PEM, clé privée dedans ou à côté (.key).")
        .build();
    let current = api::client_cert_path();
    let row = adw::ActionRow::builder()
        .title("Certificat")
        .subtitle(current.as_ref().map_or("Aucun".into(), |path| path.display().to_string()))
        .build();
    let choose = gtk::Button::builder().label("Choisir…").valign(gtk::Align::Center).build();
    let remove = gtk::Button::builder().label("Retirer").valign(gtk::Align::Center).css_classes(["destructive-action"]).visible(current.is_some()).build();
    let window = dialog.clone().upcast::<gtk::Window>();
    choose.connect_clicked(glib::clone!(#[weak] row, #[weak] remove, move |_| {
        let window = window.clone();
        glib::spawn_future_local(async move {
            let Ok(file) = gtk::FileDialog::builder().title("Certificat client (PEM)").build().open_future(Some(&window)).await else { return };
            let Some(path) = file.path() else { return };
            match api::set_client_cert(Some(&path)) {
                // ponytail: the server connection keeps its HTTP agent; a restart picks the certificate up.
                Ok(()) => {
                    row.set_subtitle(&format!("{} · actif au prochain lancement de l'app", path.display()));
                    remove.set_visible(true);
                }
                Err(error) => toast(&format!("Certificat refusé : {error}")),
            }
        });
    }));
    remove.connect_clicked(glib::clone!(#[weak] row, move |button| {
        if api::set_client_cert(None).is_ok() {
            row.set_subtitle("Aucun");
            button.set_visible(false);
        }
    }));
    row.add_suffix(&choose);
    row.add_suffix(&remove);
    group.add(&row);
    group
}

#[derive(serde::Deserialize)]
struct Grant {
    id: String,
    name: String,
    scopes: Vec<String>,
}

fn scope_name(scope: &str) -> &str {
    match scope {
        "read" => "Lire",
        "organize" => "Organiser",
        "send" => "Envoyer",
        "unsubscribe" => "Se désabonner",
        other => other,
    }
}

/// AI assistants (MCP) on the server: the address to give them, who is connected, manual tokens.
pub fn ai_page(dialog: &adw::Window) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder().name("ai").title("Assistant IA").icon_name("omb-assistant-symbolic").build();
    let router = client();
    if !router.is_remote() {
        let group = adw::PreferencesGroup::builder()
            .description("Disponible quand l'app est connectée à un serveur Open Mailbox (Réglages › Serveurs).")
            .build();
        page.add(&group);
        return page;
    }
    let endpoint = format!("{}/api/mcp", router.primary.base);
    let connect = adw::PreferencesGroup::builder()
        .title("Connecter un assistant")
        .description("Dans Claude (Réglages › Connecteurs › Ajouter un connecteur personnalisé) ou un autre assistant compatible MCP, colle cette adresse. Une page Open Mailbox s'ouvrira pour te connecter et choisir ce que l'assistant aura le droit de faire.")
        .build();
    let address = adw::ActionRow::builder().title(&endpoint).css_classes(["property"]).build();
    let copy = gtk::Button::builder().icon_name("edit-copy-symbolic").tooltip_text("Copier").valign(gtk::Align::Center).css_classes(["flat"]).build();
    copy.connect_clicked(move |button| {
        button.clipboard().set_text(&endpoint);
        toast("Adresse copiée");
    });
    address.add_suffix(&copy);
    connect.add(&address);
    page.add(&connect);

    let connected = adw::PreferencesGroup::builder().title("Assistants connectés").description("Déconnecter un assistant lui retire l'accès immédiatement.").build();
    let list = gtk::ListBox::builder().css_classes(["boxed-list"]).selection_mode(gtk::SelectionMode::None).build();
    connected.add(&list);
    page.add(&connected);
    let fill = {
        let (connected, dialog) = (list.clone(), dialog.clone());
        move || {
            let (connected, dialog) = (connected.clone(), dialog.clone());
            glib::spawn_future_local(async move {
                let grants: Vec<Grant> = rpc::<Value>("mcpGrants", json!([])).await.ok().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
                connected.remove_all();
                if grants.is_empty() {
                    connected.append(&adw::ActionRow::builder().title("Aucun assistant connecté.").build());
                }
                for grant in grants {
                    let row = adw::ActionRow::builder()
                        .title(&grant.name)
                        .subtitle(grant.scopes.iter().map(|s| scope_name(s)).collect::<Vec<_>>().join(" · "))
                        .build();
                    let revoke = gtk::Button::builder().label("Déconnecter").valign(gtk::Align::Center).css_classes(["destructive-action"]).build();
                    let (id, name, dialog, row_) = (grant.id.clone(), grant.name.clone(), dialog.clone(), row.clone());
                    let group = connected.clone();
                    revoke.connect_clicked(move |_| {
                        let (id, name, dialog, row, group) = (id.clone(), name.clone(), dialog.clone(), row_.clone(), group.clone());
                        glib::spawn_future_local(async move {
                            let confirm = adw::AlertDialog::new(Some(&format!("Déconnecter « {name} » ?")), Some("Il n'aura plus accès à tes mails."));
                            confirm.add_response("cancel", "Annuler");
                            confirm.add_response("revoke", "Déconnecter");
                            confirm.set_response_appearance("revoke", adw::ResponseAppearance::Destructive);
                            confirm.set_close_response("cancel");
                            if confirm.choose_future(Some(&dialog)).await == "revoke" {
                                match rpc::<Value>("mcpRevoke", json!([id])).await {
                                    Ok(_) => group.remove(&row),
                                    Err(error) => toast(&error),
                                }
                            }
                        });
                    });
                    row.add_suffix(&revoke);
                    connected.append(&row);
                }
            });
        }
    };
    fill();

    let manual = adw::PreferencesGroup::builder()
        .title("Jeton manuel (Claude Code, scripts)")
        .description("Pour les outils qui ne savent pas ouvrir la page de connexion : choisis les droits, puis crée un jeton.")
        .build();
    let read = adw::SwitchRow::builder().title("Lire").subtitle("Dossiers, recherche, contenu des mails").active(true).sensitive(false).build();
    let organize = adw::SwitchRow::builder().title("Organiser").subtitle("Lu / non lu, suivi, déplacer, archiver, dossiers").build();
    let send = adw::SwitchRow::builder().title("Envoyer").subtitle("Envoyer des mails en ton nom").build();
    let unsubscribe = adw::SwitchRow::builder().title("Se désabonner").subtitle("Quitter des newsletters (lien un-clic ou mail de désabonnement)").build();
    for row in [&read, &organize, &send, &unsubscribe] {
        manual.add(row);
    }
    let create = gtk::Button::builder().label("Créer un jeton").css_classes(["suggested-action", "pill"]).halign(gtk::Align::Center).margin_top(12).build();
    let token = adw::ActionRow::builder().title("Jeton d'accès").subtitle("Copie-le maintenant : il ne sera plus affiché.").visible(false).css_classes(["property"]).build();
    manual.add(&token);
    {
        let (token, fill) = (token.clone(), fill.clone());
        create.connect_clicked(move |_| {
            let mut scopes = vec!["read"];
            for (row, scope) in [(&organize, "organize"), (&send, "send"), (&unsubscribe, "unsubscribe")] {
                if row.is_active() {
                    scopes.push(scope);
                }
            }
            let (token, fill) = (token.clone(), fill.clone());
            glib::spawn_future_local(async move {
                match rpc::<String>("mcpCreateToken", json!(["Jeton manuel", scopes])).await {
                    Ok(created) => {
                        token.set_title(&created);
                        token.set_visible(true);
                        token.clipboard().set_text(&created);
                        toast("Jeton copié dans le presse-papiers");
                        fill();
                    }
                    Err(error) => toast(&error),
                }
            });
        });
    }
    page.add(&manual);
    let actions = adw::PreferencesGroup::new();
    actions.add(&create);
    page.add(&actions);
    page
}

pub fn about_page() -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder().name("about").title("À propos").icon_name("help-about-symbolic").build();
    let group = adw::PreferencesGroup::new();
    let logo = gtk::Image::builder().icon_name("fr.croci.openmailbox").pixel_size(96).margin_top(12).build();
    group.add(&logo);
    group.add(&gtk::Label::builder().label("Open Mailbox").css_classes(["title-1"]).margin_top(12).build());
    group.add(&gtk::Label::builder().label(format!("Version {}", env!("CARGO_PKG_VERSION"))).css_classes(["dim-label"]).build());
    page.add(&group);
    let links = adw::PreferencesGroup::new();
    for (title, url) in [("Code source", "https://github.com/Louis73cr/openmailbox"), ("Signaler un problème", "https://github.com/Louis73cr/openmailbox/issues")] {
        let row = adw::ActionRow::builder().title(title).activatable(true).build();
        row.add_suffix(&gtk::Image::from_icon_name("adw-external-link-symbolic"));
        row.connect_activated(move |_| api::open_externally(url));
        links.add(&row);
    }
    page.add(&links);
    page
}

#[cfg(test)]
mod tests {
    #[test]
    fn trusted_images_match_address_or_domain() {
        let entries = vec!["eve@x.fr".to_owned(), "@dpd.fr".to_owned()];
        assert!(super::trusted(&entries, "Eve@X.fr"));
        assert!(super::trusted(&entries, "predict@information.dpd.fr"));
        assert!(super::trusted(&entries, "a@dpd.fr"));
        assert!(!super::trusted(&entries, "a@notdpd.fr"));
        assert!(!super::trusted(&entries, "bob@x.fr"));
    }
}
