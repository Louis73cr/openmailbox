//! Device sync (docs/vault/README.md, phases 2 and 3), opt-in from Préférences → Appareils. The
//! chain lives in mail-web (`sync*` RPC); this file maps the desktop's accounts to records and back,
//! like the mobile app (src/core/deviceSync.ts: same record names and values, so they interoperate).
//! The chain is stored by the server the desktop is signed in to (mail-web, in-process): remote mode
//! only, since "Sur cet ordinateur" has no server the other devices can reach.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::rc::Rc;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use mail_ffi::device_sync::{ChainStatus, SyncDeviceInfo, SyncRecord};
use mail_ffi::{Account, AccountConfig, Pop3Options, ServerEndpoint};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api::Client;
use crate::dialogs::alert;
use crate::{refresh_sidebar, rpc, toast, ui, vault};

// ---- State ----

/// What this desktop remembers (0600, next to settings.json), for one server.
#[derive(Serialize, Deserialize, Default)]
struct State {
    place: String,
    /// Chain code whose content is applied: created, restored or compared by the user.
    confirmed: Option<String>,
    /// Chain code of the last full sync: until then, everything local is new to the chain.
    synced: Option<String>,
    /// Record keys received but not applied yet: retried, never pushed back.
    pending: Vec<String>,
}

fn state_path() -> std::path::PathBuf {
    glib::user_config_dir().join("openmailbox/device-sync.json")
}

fn place() -> String {
    let client = crate::client();
    if client.is_remote() { client.primary.base.clone() } else { "local".into() }
}

impl State {
    fn load() -> State {
        let place = place();
        match std::fs::read(state_path()).ok().and_then(|bytes| serde_json::from_slice::<State>(&bytes).ok()) {
            Some(state) if state.place == place => state,
            _ => State { place, ..State::default() },
        }
    }

    fn save(&self) -> Result<(), String> {
        let path = state_path();
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        vault::write_private(&path, &serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?)
    }
}

// ---- Records ----

type Snapshot = BTreeMap<String, String>;

fn key(object: &str, field: &str) -> String {
    format!("{object}\n{field}")
}

fn split(key: &str) -> (&str, &str) {
    key.split_once('\n').unwrap_or((key, ""))
}

fn snapshot(records: Vec<SyncRecord>) -> Snapshot {
    records.into_iter().filter_map(|r| Some((key(&r.object, &r.field), r.value?))).collect()
}

/// `account/<email>` `config`, as mobile's `JSON.stringify({username, imap, smtp, pop3})` (same key
/// order; `pop3` left out for IMAP, as `undefined` is there).
#[derive(Serialize, Deserialize)]
struct Servers {
    username: String,
    imap: ServerEndpoint,
    smtp: ServerEndpoint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pop3: Option<Pop3Options>,
}

/// The records this desktop has: accounts (`config`, `password`) and their `identity` `name`.
/// Labels, aliases, signatures and settings are mobile's: left alone, never pushed or deleted.
fn managed(key: &str) -> bool {
    match split(key) {
        (object, "config" | "password") => object.starts_with("account/"),
        (object, "name") => object.starts_with("identity/"),
        _ => false,
    }
}

/// No `password`: the server keeps them and never returns them.
fn local_records(accounts: &[Account]) -> Snapshot {
    let mut records = Snapshot::new();
    for account in accounts {
        let servers = Servers { username: account.username.clone(), imap: account.imap.clone(), smtp: account.smtp.clone(), pop3: account.pop3.clone() };
        records.insert(key(&format!("account/{}", account.email), "config"), serde_json::to_string(&servers).unwrap());
        records.insert(key(&format!("identity/{}", account.email), "name"), account.display_name.clone());
    }
    records
}

/// Three-way merge against `base` (the chain at the previous sync), as mobile's `plan`: changed
/// here → pushed (missing → deleted), changed only remotely → applied; `pending` is never pushed.
fn plan(base: &Snapshot, local: &Snapshot, remote: &Snapshot, pending: &HashSet<String>) -> (Vec<SyncRecord>, Vec<String>) {
    let (mut push, mut apply) = (Vec::new(), Vec::new());
    let keys: BTreeSet<&String> = base.keys().chain(local.keys()).chain(remote.keys()).filter(|k| managed(k)).collect();
    for key in keys {
        let mine = local.get(key);
        if mine == remote.get(key) {
            continue;
        }
        if !pending.contains(key) && mine != base.get(key) {
            let (object, field) = split(key);
            push.push(SyncRecord { object: object.into(), field: field.into(), value: mine.cloned() });
        } else {
            apply.push(key.clone());
        }
    }
    (push, apply)
}

/// Applies one remote object; accounts first (identities need them).
fn apply_object(client: &Client, object: &str, fields: &[&str], remote: &Snapshot, list: &mut Vec<Account>) -> Result<bool, String> {
    let Some((kind, email)) = object.split_once('/') else { return Ok(false) };
    let value = |object: &str, field: &str| remote.get(&key(object, field));
    let local = list.iter().find(|account| account.email == email).cloned();
    match (kind, value(object, "config"), local) {
        // Removed on another device.
        ("account", None, Some(local)) if fields.contains(&"config") => {
            client.call::<()>("removeAccount", json!([local.id]))?;
            list.retain(|account| account.id != local.id);
            Ok(true)
        }
        ("account", Some(config), None) => {
            let password = value(object, "password").ok_or("no password yet")?;
            let servers: Servers = serde_json::from_str(config).map_err(|e| e.to_string())?;
            let identity = format!("identity/{email}");
            let config = AccountConfig {
                email: email.into(),
                display_name: value(&identity, "name").cloned().unwrap_or_else(|| email.into()),
                username: servers.username,
                imap: servers.imap,
                smtp: servers.smtp,
            };
            let account: Account = client.call("addAccount", json!([config, password, servers.pop3]))?;
            let _ = client.call::<()>("syncNow", json!([account.id]));
            list.push(account);
            Ok(true)
        }
        ("account", Some(_), Some(local)) if fields.contains(&"password") => {
            if let Some(password) = value(object, "password") {
                client.call::<()>("updatePassword", json!([local.id, password]))?;
            }
            Ok(false)
        }
        ("identity", _, None) => Err("account not added yet".into()),
        ("identity", _, Some(local)) => match value(object, "name") {
            Some(name) if *name != local.display_name => {
                client.call::<()>("renameAccount", json!([local.id, name]))?;
                Ok(true)
            }
            _ => Ok(false),
        },
        _ => Ok(false),
    }
}

/// `(keys that could not be applied, accounts changed)`.
fn apply(client: &Client, keys: &[String], remote: &Snapshot, accounts: &[Account]) -> (Vec<String>, bool) {
    let mut objects: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for key in keys {
        let (object, field) = split(key);
        objects.entry(object).or_default().push(field);
    }
    let mut ordered: Vec<_> = objects.into_iter().collect();
    ordered.sort_by_key(|(object, _)| !object.starts_with("account/"));
    let (mut list, mut failed, mut changed) = (accounts.to_vec(), Vec::new(), false);
    for (object, fields) in ordered {
        match apply_object(client, object, &fields, remote, &mut list) {
            Ok(applied) => changed |= applied,
            Err(_) => failed.extend(fields.iter().map(|field| key(object, field))),
        }
    }
    (failed, changed)
}

static RUNNING: Mutex<()> = Mutex::new(());
/// Chain state at the end of the previous sync in this process.
static BASE: Mutex<Option<Snapshot>> = Mutex::new(None);

/// Pulls, applies, pushes (blocking). `None`: on this computer (no sync). The `bool`: accounts changed.
fn run() -> Result<Option<(ChainStatus, bool)>, String> {
    let _running = RUNNING.lock().unwrap();
    let client = crate::client();
    if !client.is_remote() {
        return Ok(None);
    }
    let mut state = State::load();
    let before: ChainStatus = client.call("syncStatus", json!([]))?;
    if !before.member {
        return Ok(Some((before, false)));
    }
    // A chain the user has not confirmed: nothing applied, nothing pushed.
    if before.chain_code.is_none() || state.confirmed != before.chain_code {
        return Ok(Some((client.call("syncPull", json!([]))?, false)));
    }
    let mut base = BASE.lock().unwrap();
    let previous = match base.take() {
        _ if state.synced != before.chain_code => Snapshot::new(),
        Some(previous) => previous,
        None => snapshot(client.call("syncRecords", json!([]))?),
    };
    let status: ChainStatus = client.call("syncPull", json!([]))?;
    let remote = snapshot(client.call("syncRecords", json!([]))?);
    let accounts: Vec<Account> = client.call("listAccounts", json!([]))?;
    // Received passwords count as known here (new accounts are added with them).
    let mut local = local_records(&accounts);
    local.extend(remote.iter().filter(|(key, _)| split(key).1 == "password").map(|(k, v)| (k.clone(), v.clone())));
    local.retain(|key, _| managed(key));
    let pending: HashSet<String> = state.pending.iter().cloned().collect();
    let (push, keys) = plan(&previous, &local, &remote, &pending);
    let (failed, changed) = apply(&client.primary, &keys, &remote, &accounts);
    state.pending = failed;
    // The server is a chain member: it publishes its accounts with the passwords it holds.
    client.call::<serde_json::Value>("syncPublishAccounts", json!([]))?;
    let status = if push.is_empty() { status } else { client.call("syncPush", json!([push]))? };
    *base = Some(snapshot(client.call("syncRecords", json!([]))?));
    state.synced = before.chain_code;
    state.save()?;
    Ok(Some((status, changed)))
}

pub async fn sync_now() -> Result<(), String> {
    if let Some((_, true)) = gio::spawn_blocking(run).await.unwrap_or_else(|_| Err("erreur interne".into()))? {
        refresh_sidebar().await;
    }
    Ok(())
}

fn tick() {
    glib::spawn_future_local(async {
        if let Err(error) = sync_now().await {
            eprintln!("device sync: {error}");
        }
    });
}

/// At start, then every 5 minutes (changes made on other devices).
pub fn start() {
    tick();
    glib::timeout_add_seconds_local(300, || {
        tick();
        glib::ControlFlow::Continue
    });
}

thread_local! {
    static SOON: Cell<Option<glib::SourceId>> = const { Cell::new(None) };
}

/// A local account change (added, removed, renamed, password): synced 2 s later, as mobile's
/// `requestSync` (several changes in a row make one sync). Main thread.
pub fn request_sync() {
    if let Some(previous) = SOON.take() {
        previous.remove();
    }
    SOON.set(Some(glib::timeout_add_seconds_local_once(2, || {
        SOON.set(None);
        tick();
    })));
}

// ---- UI ----

/// The created, restored or compared chain becomes the one this desktop applies; then a sync.
async fn trust(status: &ChainStatus) {
    let mut state = State::load();
    state.confirmed = status.chain_code.clone();
    if let Err(error) = state.save() {
        toast(&error);
        return;
    }
    if let Err(error) = sync_now().await {
        toast(&error);
    }
}

fn ago(unix: u64) -> String {
    if unix == 0 {
        return "Jamais".into();
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    match now.saturating_sub(unix) {
        s if s < 60 => "Il y a moins d'une minute".into(),
        s if s < 3600 => format!("Il y a {} min", s / 60),
        s if s < 86_400 => format!("Il y a {} h", s / 3600),
        s => format!("Il y a {} j", s / 86_400),
    }
}

/// 64 hex chars in groups of 4.
fn grouped(fingerprint: &str) -> String {
    fingerprint.as_bytes().chunks(4).map(|chunk| String::from_utf8_lossy(chunk)).collect::<Vec<_>>().join(" ")
}

fn button(label: &str) -> gtk::Button {
    gtk::Button::builder().label(label).valign(gtk::Align::Center).build()
}

fn row(title: &str, subtitle: &str, action: &gtk::Button) -> adw::ActionRow {
    let row = adw::ActionRow::builder().title(title).subtitle(subtitle).build();
    row.add_suffix(action);
    row
}

fn qr_picture(text: &str) -> Option<gtk::Picture> {
    let code = qrcode::QrCode::new(text.as_bytes()).ok()?;
    let (modules, scale, quiet) = (code.width(), 8, 4);
    let size = (modules + 2 * quiet) * scale;
    let mut pixels = vec![255u8; size * size * 3];
    for (index, color) in code.to_colors().into_iter().enumerate() {
        if color != qrcode::Color::Dark {
            continue;
        }
        let (x, y) = ((index % modules + quiet) * scale, (index / modules + quiet) * scale);
        for line in y..y + scale {
            pixels[(line * size + x) * 3..(line * size + x + scale) * 3].fill(0);
        }
    }
    let texture = gdk::MemoryTexture::new(size as i32, size as i32, gdk::MemoryFormat::R8g8b8, &glib::Bytes::from_owned(pixels), size * 3);
    let picture = gtk::Picture::for_paintable(&texture);
    picture.set_size_request(260, 260);
    Some(picture)
}

/// Asks to compare the chain codes; `true` when they match. Dismissed: neither (asked again later).
async fn compare(parent: &gtk::Widget, status: &ChainStatus) -> Option<bool> {
    let code = status.chain_code.clone().unwrap_or_default();
    let dialog = adw::AlertDialog::new(Some("Comparez les codes"), None);
    dialog.set_body_use_markup(true);
    dialog.set_body(&format!(
        "L'appareil qui vous a ajouté affiche-t-il ce code ?\n\n<span size=\"x-large\" font_family=\"monospace\">{}</span>\n\nS'il est différent, quelqu'un d'autre a pu ajouter cet ordinateur : rien n'est synchronisé.",
        glib::markup_escape_text(&code)
    ));
    dialog.add_response("different", "Non, différent");
    dialog.add_response("same", "Oui, identique");
    dialog.set_response_appearance("different", adw::ResponseAppearance::Destructive);
    dialog.set_response_appearance("same", adw::ResponseAppearance::Suggested);
    dialog.set_close_response("later");
    match dialog.choose_future(Some(parent)).await.as_str() {
        "same" => Some(true),
        "different" => Some(false),
        _ => None,
    }
}

/// Codes differ: nothing is applied or pushed until confirmed.
async fn leave(parent: &gtk::Widget) {
    alert(parent, "Synchronisation non confirmée", "Rien n'est synchronisé avec cette chaîne. Retirez cet appareil depuis un de vos appareils de confiance.").await;
}

/// The 24 words, once, until "J'ai noté les 24 mots". `skippable`: "Continuer sans" too, after a
/// warning; `false` then.
pub(crate) async fn show_words(parent: &gtk::Widget, words: &str, body: &str, skippable: bool) -> bool {
    let grid = gtk::Grid::builder().column_spacing(18).row_spacing(6).halign(gtk::Align::Center).build();
    for (index, word) in words.split_whitespace().enumerate() {
        let label = gtk::Label::builder().label(format!("{}. {word}", index + 1)).xalign(0.0).selectable(true).css_classes(["monospace"]).build();
        grid.attach(&label, (index / 6) as i32, (index % 6) as i32, 1, 1);
    }
    let noted = gtk::CheckButton::builder().label("J'ai noté les 24 mots").halign(gtk::Align::Center).build();
    let fields = gtk::Box::new(gtk::Orientation::Vertical, 12);
    fields.append(&grid);
    fields.append(&noted);
    let dialog = adw::AlertDialog::new(Some("Vos 24 mots de secours"), Some(body));
    dialog.set_extra_child(Some(&fields));
    if skippable {
        dialog.add_response("skip", "Continuer sans");
    }
    dialog.add_response("done", "Terminé");
    dialog.set_response_enabled("done", false);
    dialog.set_close_response("close");
    let enable = dialog.clone();
    noted.connect_toggled(move |check| enable.set_response_enabled("done", check.is_active()));
    loop {
        match dialog.clone().choose_future(Some(parent)).await.as_str() {
            "done" => return true,
            "skip" => {
                let warning = adw::AlertDialog::new(
                    Some("Continuer sans les 24 mots ?"),
                    Some("Ces mots ne seront plus affichés. Sans eux, une phrase de passe oubliée rend vos mails illisibles sur cet ordinateur."),
                );
                warning.add_response("back", "Revenir aux mots");
                warning.add_response("skip", "Continuer sans");
                warning.set_response_appearance("skip", adw::ResponseAppearance::Destructive);
                warning.set_close_response("back");
                if warning.choose_future(Some(parent)).await == "skip" {
                    return false;
                }
            }
            _ => {}
        }
    }
}

/// "Ajouter cet ordinateur": QR + text, then waits (10 minutes) until another device adds it.
async fn offer(parent: &gtk::Widget) {
    let text = match rpc::<String>("syncOfferQr", json!([])).await {
        Ok(text) => text,
        Err(error) => return toast(&error),
    };
    let content = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).margin_start(24).margin_end(24).margin_bottom(24).build();
    content.append(
        &gtk::Label::builder()
            .label("Sur un appareil déjà synchronisé : Appareils → Ajouter un appareil, puis scannez ce code ou collez le texte ci-dessous.")
            .wrap(true)
            .justify(gtk::Justification::Center)
            .build(),
    );
    if let Some(picture) = qr_picture(&text) {
        content.append(&picture);
    }
    content.append(&gtk::Label::builder().label(&text).wrap(true).wrap_mode(gtk::pango::WrapMode::Char).selectable(true).css_classes(["monospace", "caption"]).build());
    let copy = gtk::Button::builder().label("Copier le texte").halign(gtk::Align::Center).css_classes(["pill"]).build();
    let copied = text.clone();
    copy.connect_clicked(move |button| {
        button.clipboard().set_text(&copied);
        toast("Texte copié");
    });
    content.append(&copy);
    let waiting = gtk::Box::builder().spacing(8).halign(gtk::Align::Center).build();
    waiting.append(&gtk::Spinner::builder().spinning(true).build());
    waiting.append(&gtk::Label::new(Some("En attente de l'autre appareil…")));
    content.append(&waiting);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&content));
    let dialog = adw::Dialog::builder().title("Ajouter cet ordinateur").content_width(420).child(&view).build();
    let closed = Rc::new(Cell::new(false));
    let flag = closed.clone();
    dialog.connect_closed(move |_| flag.set(true));
    dialog.present(Some(parent));
    let deadline = Instant::now() + Duration::from_secs(600);
    let status = loop {
        glib::timeout_future(Duration::from_secs(3)).await;
        if closed.get() {
            return;
        }
        if Instant::now() > deadline {
            dialog.close();
            return alert(parent, "Code expiré", "Personne n'a ajouté cet ordinateur à temps. Recommencez.").await;
        }
        if let Ok(status) = rpc::<ChainStatus>("syncPull", json!([])).await
            && status.member
        {
            break status;
        }
    };
    dialog.close();
    match compare(parent, &status).await {
        Some(true) => trust(&status).await,
        Some(false) => leave(parent).await,
        None => {}
    }
}

/// "Ajouter un appareil": the other device's `omb-sync:` text, then the chain code to compare.
async fn add_device(parent: &gtk::Widget) {
    let dialog = adw::AlertDialog::new(
        Some("Ajouter un appareil"),
        Some("Sur le nouvel appareil : Appareils → Ajouter cet appareil. Collez ici le texte affiché sous son code QR."),
    );
    let entry = gtk::Entry::builder().placeholder_text("omb-sync:…").activates_default(true).build();
    dialog.set_extra_child(Some(&entry));
    dialog.add_response("cancel", "Annuler");
    dialog.add_response("add", "Ajouter");
    dialog.set_response_appearance("add", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("add"));
    dialog.set_close_response("cancel");
    if dialog.choose_future(Some(parent)).await != "add" {
        return;
    }
    let added = rpc::<String>("syncAddDevice", json!([json!(entry.text().trim())])).await;
    let status = rpc::<ChainStatus>("syncStatus", json!([])).await;
    match (added, status) {
        (Ok(fingerprint), Ok(status)) => {
            let done = adw::AlertDialog::new(Some("Appareil ajouté"), None);
            done.set_body_use_markup(true);
            done.set_body(&format!(
                "Le nouvel appareil doit afficher ce code :\n\n<span size=\"x-large\" font_family=\"monospace\">{}</span>\n\nS'il affiche un autre code, retirez l'appareil {}… de la liste.",
                glib::markup_escape_text(status.chain_code.as_deref().unwrap_or("")),
                &fingerprint[..fingerprint.len().min(9)]
            ));
            done.add_response("ok", "OK");
            done.choose_future(Some(parent)).await;
        }
        (Err(error), _) | (_, Err(error)) => toast(&format!("Ajout impossible : {error}")),
    }
}

/// First start without accounts: add one, or get them from the user's other devices.
pub async fn welcome() {
    let window = ui().window.clone();
    if !crate::client().is_remote() {
        return crate::dialogs::add_account(&window);
    }
    let dialog = adw::AlertDialog::new(Some("Bienvenue"), Some("Ajoutez un compte mail, ou retrouvez ceux de vos autres appareils Open Mailbox."));
    dialog.add_response("restore", "Depuis mes appareils");
    dialog.add_response("add", "Ajouter un compte");
    dialog.set_response_appearance("add", adw::ResponseAppearance::Suggested);
    dialog.set_close_response("close");
    match dialog.choose_future(Some(&window)).await.as_str() {
        "add" => crate::dialogs::add_account(&window),
        "restore" => {
            crate::dialogs::preferences(&window, "devices");
        }
        _ => {}
    }
}

#[derive(Clone)]
struct View {
    page: adw::PreferencesPage,
    groups: Rc<RefCell<Vec<adw::PreferencesGroup>>>,
}

/// Préférences → Appareils.
pub fn page() -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder().name("devices").title("Appareils").icon_name("phone-symbolic").build();
    View { page: page.clone(), groups: Rc::default() }.refresh();
    page
}

impl View {
    fn add(&self, group: adw::PreferencesGroup) {
        self.page.add(&group);
        self.groups.borrow_mut().push(group);
    }

    fn parent(&self) -> gtk::Widget {
        self.page.upcast_ref::<gtk::Widget>().clone()
    }

    fn refresh(&self) {
        let view = self.clone();
        glib::spawn_future_local(async move { view.fill().await });
    }

    /// `run` on click, then the page is rebuilt.
    fn on_click<F: std::future::Future<Output = ()> + 'static>(&self, button: &gtk::Button, run: impl Fn(gtk::Widget) -> F + 'static) {
        let view = self.clone();
        button.connect_clicked(move |_| {
            let (view, work) = (view.clone(), run(view.parent()));
            glib::spawn_future_local(async move {
                work.await;
                view.refresh();
            });
        });
    }

    async fn fill(&self) {
        for group in self.groups.take() {
            self.page.remove(&group);
        }
        let state = State::load();
        let group = adw::PreferencesGroup::builder()
            .title("Appareils et synchronisation")
            .description("Retrouvez vos comptes et leurs mots de passe sur vos autres appareils Open Mailbox, chiffrés de bout en bout entre les appareils de la chaîne.")
            .build();
        self.add(group.clone());
        if !crate::client().is_remote() {
            group.add(&adw::ActionRow::builder().title("Synchronisation indisponible").subtitle("Elle passe par un serveur Open Mailbox : choisissez-le dans Général → Où sont mes mails.").build());
            return;
        }
        let notice = adw::ActionRow::builder()
            .title("Ce serveur est un appareil de la chaîne : il peut lire vos données synchronisées.")
            .title_lines(0)
            .build();
        notice.add_prefix(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
        group.add(&notice);
        let status = match rpc::<ChainStatus>("syncStatus", json!([])).await {
            Ok(status) => status,
            Err(error) => {
                group.add(&adw::ActionRow::builder().title("Synchronisation indisponible").subtitle(&error).build());
                return;
            }
        };
        if !status.member {
            let create = button("Créer…");
            self.on_click(&create, |parent| async move {
                match rpc::<String>("syncCreate", json!([])).await {
                    Ok(words) => {
                        show_words(
                            &parent,
                            &words,
                            "Notez-les sur papier et gardez-les en lieu sûr : ils retrouvent vos comptes si vous perdez tous vos appareils. Ils ne seront plus affichés.",
                            false,
                        )
                        .await;
                        if let Ok(status) = rpc::<ChainStatus>("syncStatus", json!([])).await {
                            trust(&status).await;
                        }
                    }
                    Err(error) => toast(&error),
                }
            });
            group.add(&row("Activer la synchronisation", "Premier appareil : vous recevez 24 mots de secours", &create));
            let add = button("Ajouter…");
            self.on_click(&add, |parent| async move { offer(&parent).await });
            group.add(&row("Ajouter cet ordinateur", "Depuis un appareil déjà synchronisé (code QR)", &add));
            let restore = button("Restaurer…");
            self.on_click(&restore, |parent| async move {
                let dialog = adw::AlertDialog::new(Some("Restaurer avec les 24 mots"), Some("Saisissez vos 24 mots de secours, séparés par des espaces."));
                let entry = gtk::Entry::builder().activates_default(true).build();
                dialog.set_extra_child(Some(&entry));
                dialog.add_response("cancel", "Annuler");
                dialog.add_response("restore", "Restaurer");
                dialog.set_response_appearance("restore", adw::ResponseAppearance::Suggested);
                dialog.set_default_response(Some("restore"));
                dialog.set_close_response("cancel");
                if dialog.choose_future(Some(&parent)).await != "restore" {
                    return;
                }
                let words = entry.text().split_whitespace().map(str::to_lowercase).collect::<Vec<_>>().join(" ");
                match rpc::<ChainStatus>("syncRestore", json!([json!(words)])).await {
                    Ok(status) => trust(&status).await,
                    Err(error) => alert(&parent, "Restauration impossible", &error).await,
                }
            });
            group.add(&row("Restaurer avec les 24 mots", "Tous vos appareils sont perdus", &restore));
            return;
        }
        if status.chain_code.is_some() && state.confirmed != status.chain_code {
            let check = button("Comparer…");
            let unconfirmed = status.clone();
            self.on_click(&check, move |parent| {
                let status = unconfirmed.clone();
                async move {
                    match compare(&parent, &status).await {
                        Some(true) => trust(&status).await,
                        Some(false) => leave(&parent).await,
                        None => {}
                    }
                }
            });
            group.add(&row("Synchronisation à confirmer", "Comparez le code avec l'appareil qui a ajouté cet ordinateur", &check));
        }
        let sync = button("Synchroniser");
        self.on_click(&sync, |_| async {
            if let Err(error) = sync_now().await {
                toast(&error);
            }
        });
        group.add(&row("Dernière synchro vérifiée", &ago(status.last_verified), &sync));
        let add = button("Ajouter…");
        self.on_click(&add, |parent| async move { add_device(&parent).await });
        group.add(&row("Ajouter un appareil", "Avec le code affiché par le nouvel appareil", &add));

        let devices = adw::PreferencesGroup::builder().title("Appareils").build();
        self.add(devices.clone());
        // Long codes wrap (subtitle, word-char) instead of being cut.
        let code = adw::ActionRow::builder()
            .title("Code de la chaîne")
            .subtitle(glib::markup_escape_text(status.chain_code.as_deref().unwrap_or("?")))
            .subtitle_lines(0)
            .subtitle_selectable(true)
            .build();
        code.add_css_class("property");
        devices.add(&code);
        for device in rpc::<Vec<SyncDeviceInfo>>("syncDevices", json!([])).await.unwrap_or_default() {
            let title = match (device.is_self, device.is_recovery) {
                (true, _) => "Cet ordinateur",
                (_, true) => "Secours (24 mots)",
                _ => "Appareil",
            };
            let line = adw::ActionRow::builder().title(title).subtitle(grouped(&device.fingerprint)).subtitle_selectable(true).build();
            line.add_css_class("property");
            // The chain refuses to remove the recovery device.
            if !device.is_self && !device.is_recovery {
                let revoke = gtk::Button::builder().label("Retirer…").valign(gtk::Align::Center).css_classes(["destructive-action"]).build();
                self.on_click(&revoke, move |parent| {
                    let device = device.clone();
                    async move { revoke_device(&parent, &device).await }
                });
                line.add_suffix(&revoke);
            }
            devices.add(&line);
        }
    }
}

async fn revoke_device(parent: &gtk::Widget, device: &SyncDeviceInfo) {
    let (heading, body) = ("Retirer cet appareil ?", "Il ne recevra plus vos comptes ni vos changements. Ce qu'il a déjà reçu y reste : changez vos mots de passe si l'appareil est perdu ou volé.");
    let dialog = adw::AlertDialog::new(Some(heading), Some(body));
    dialog.add_response("cancel", "Annuler");
    dialog.add_response("revoke", "Retirer");
    dialog.set_response_appearance("revoke", adw::ResponseAppearance::Destructive);
    dialog.set_close_response("cancel");
    if dialog.choose_future(Some(parent)).await == "revoke" {
        match rpc::<ChainStatus>("syncRevoke", json!([json!(device.fingerprint)])).await {
            Ok(_) => toast("Appareil retiré"),
            Err(error) => toast(&error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(id: &str, email: &str) -> Account {
        serde_json::from_value(json!({
            "id": id, "email": email, "displayName": "Anna", "username": email, "color": 0,
            "imap": { "host": "imap.example.fr", "port": 993, "security": 0 },
            "smtp": { "host": "smtp.example.fr", "port": 587, "security": 1 },
        }))
        .unwrap()
    }

    #[test]
    fn records_match_mobile() {
        let local = local_records(&[account("1", "a@example.fr")]);
        // deviceSync.ts: JSON.stringify({ username, imap: { host, port, security }, smtp }).
        assert_eq!(
            local[&key("account/a@example.fr", "config")],
            r#"{"username":"a@example.fr","imap":{"host":"imap.example.fr","port":993,"security":0},"smtp":{"host":"smtp.example.fr","port":587,"security":1}}"#
        );
        assert_eq!(local[&key("identity/a@example.fr", "name")], "Anna");
        assert_eq!(local.len(), 2);
        let mut pop = account("2", "b@example.fr");
        pop.pop3 = Some(Pop3Options { leave_on_server: true });
        let config = &local_records(&[pop])[&key("account/b@example.fr", "config")];
        assert!(config.ends_with(r#""smtp":{"host":"smtp.example.fr","port":587,"security":1},"pop3":{"leaveOnServer":true}}"#));
        let servers: Servers = serde_json::from_str(config).unwrap();
        assert!(servers.pop3.is_some_and(|pop3| pop3.leave_on_server));
    }

    #[test]
    fn plan_merges_three_ways_and_leaves_mobile_records_alone() {
        let snap = |pairs: &[(&str, &str, &str)]| -> Snapshot { pairs.iter().map(|(o, f, v)| (key(o, f), v.to_string())).collect() };
        let base = snap(&[("identity/a", "name", "A"), ("identity/b", "name", "B"), ("signature/a", "text", "s"), ("settings", "language", "\"fr\"")]);
        // a renamed here, b renamed elsewhere, c new here, d new elsewhere, mobile-only records absent here.
        let local = snap(&[("identity/a", "name", "A2"), ("identity/b", "name", "B"), ("identity/c", "name", "C")]);
        let remote = snap(&[("identity/a", "name", "A"), ("identity/b", "name", "B2"), ("identity/d", "name", "D"), ("signature/a", "text", "s"), ("settings", "language", "\"fr\"")]);
        let (push, apply) = plan(&base, &local, &remote, &HashSet::new());
        let pushed: Vec<_> = push.iter().map(|r| (r.object.as_str(), r.value.as_deref())).collect();
        assert_eq!(pushed, [("identity/a", Some("A2")), ("identity/c", Some("C"))]);
        assert_eq!(apply, [key("identity/b", "name"), key("identity/d", "name")]);
        // Pending keys are applied again, never pushed; a local deletion is pushed as `None`.
        let (push, apply) = plan(&base, &snap(&[]), &base, &HashSet::from([key("identity/a", "name")]));
        assert_eq!(apply, [key("identity/a", "name")]);
        assert_eq!(push.iter().map(|r| (r.object.as_str(), r.value.is_none())).collect::<Vec<_>>(), [("identity/b", true)]);
    }

    #[test]
    fn formats_for_people() {
        assert_eq!(grouped("0123456789abcdef"), "0123 4567 89ab cdef");
        assert_eq!(ago(0), "Jamais");
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(ago(now - 7200), "Il y a 2 h");
        assert!(qrcode::QrCode::new(b"omb-sync:abc").is_ok());
    }
}
