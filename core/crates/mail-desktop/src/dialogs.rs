//! Where the mail lives (this computer or a server), signing in, the vault, adding an account,
//! passwords, preferences.

use adw::prelude::*;
use gtk::{gio, glib};
use std::cell::RefCell;
use std::rc::Rc;

use mail_ffi::{Account, AccountConfig, Pop3Options, Security, ServerConfig, ServerEndpoint};
use serde_json::json;
use zeroize::Zeroizing;

use crate::api::{self, Settings};
use crate::{refresh_sidebar, rpc, toast, ui, vault};

pub(crate) fn host(url: &str) -> String {
    url::Url::parse(url).ok().and_then(|url| url.host_str().map(str::to_owned)).unwrap_or_else(|| url.to_owned())
}

pub async fn alert(parent: &gtk::Widget, heading: &str, body: &str) {
    let dialog = adw::AlertDialog::new(Some(heading), Some(body));
    dialog.add_response("ok", "OK");
    dialog.choose_future(Some(parent)).await;
}

/// `None` when dismissed. `signed_out`: the server refused the saved session.
pub async fn choose_mode(parent: &gtk::Widget, current: &Settings, signed_out: bool) -> Option<Settings> {
    let body = if signed_out {
        "Le serveur ne reconnaît plus cette session. Reconnectez-vous, ou gardez vos mails sur cet ordinateur."
    } else {
        "Sur cet ordinateur : l'application se connecte directement à vos boîtes mail, sans serveur.\n\nServeur Open Mailbox : vos comptes et vos mails restent sur le serveur, les mêmes que dans la version web et sur vos autres ordinateurs."
    };
    let dialog = adw::AlertDialog::new(Some("Où sont vos mails ?"), Some(body));
    let entry = gtk::Entry::builder()
        .placeholder_text("Adresse du serveur, ex. mail.exemple.fr")
        .text(current.server.as_deref().unwrap_or(""))
        .activates_default(true)
        .build();
    dialog.set_extra_child(Some(&entry));
    // First launch and lost sessions need an answer.
    if Settings::load().is_some() && !signed_out {
        dialog.add_response("cancel", "Annuler");
    }
    dialog.add_response("local", "Sur cet ordinateur");
    dialog.add_response("remote", "Se connecter au serveur");
    dialog.set_response_appearance("remote", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some(if current.server.is_some() { "remote" } else { "local" }));
    let chooser = dialog.clone();
    entry.connect_changed(move |entry| chooser.set_default_response(Some(if entry.text().is_empty() { "local" } else { "remote" })));
    dialog.set_close_response("cancel");
    match dialog.choose_future(Some(parent)).await.as_str() {
        "local" => Some(Settings::default()),
        "remote" if !entry.text().trim().is_empty() => sign_in(parent, &api::normalize_server(&entry.text())).await,
        "remote" => {
            alert(parent, "Adresse manquante", "Saisissez l'adresse de votre serveur Open Mailbox.").await;
            None
        }
        _ => None,
    }
}

/// A server user (name and password) or the server's OIDC provider in the browser.
async fn sign_in(parent: &gtk::Widget, server: &str) -> Option<Settings> {
    let address = server.to_owned();
    let info = match gio::spawn_blocking(move || api::server_info(&address)).await {
        Ok(Ok(info)) => info,
        Ok(Err(error)) => {
            alert(parent, "Serveur non vérifié", &error).await;
            return None;
        }
        Err(_) => return None,
    };
    if !info.password && info.oidc.is_none() {
        alert(parent, "Connexion impossible", "Ce serveur Open Mailbox ne propose aucune méthode de connexion prise en charge.").await;
        return None;
    }
    let oidc = info.oidc.clone();
    let verified = format!(
        "Serveur Open Mailbox vérifié — {}, protocole v{}, version {}.",
        if info.name.is_empty() { host(server) } else { info.name.clone() },
        info.protocol_version,
        info.server_version
    );
    let mut message = format!("{verified}\n\nVotre compte sur {}.", host(server));
    let mut last_username = String::new();
    loop {
        let dialog = adw::AlertDialog::new(Some("Connexion au serveur"), Some(&message));
        let password = gtk::PasswordEntry::builder().placeholder_text("Mot de passe").show_peek_icon(true).activates_default(true).build();
        let username = gtk::Entry::builder().placeholder_text("Nom d'utilisateur").text(&last_username).build();
        let focus = if last_username.is_empty() { username.clone().upcast::<gtk::Widget>() } else { password.clone().upcast() };
        focus.connect_map(|widget| {
            widget.grab_focus();
        });
        let fields = gtk::Box::new(gtk::Orientation::Vertical, 8);
        fields.append(&username);
        fields.append(&password);
        if info.password {
            dialog.set_extra_child(Some(&fields));
        }
        dialog.add_response("cancel", "Annuler");
        if let Some((issuer, _)) = &oidc {
            dialog.add_response("oidc", &format!("Se connecter avec {}", host(issuer)));
        }
        if info.password {
            dialog.add_response("password", "Se connecter");
            dialog.set_response_appearance("password", adw::ResponseAppearance::Suggested);
            dialog.set_default_response(Some("password"));
        }
        dialog.set_close_response("cancel");
        let result = match dialog.choose_future(Some(parent)).await.as_str() {
            "password" => {
                last_username = username.text().to_string();
                let (server, username, password) = (server.to_owned(), username.text().to_string(), Zeroizing::new(password.text().to_string()));
                gio::spawn_blocking(move || api::password_login(&server, &username, &password)).await.unwrap_or_else(|_| Err("erreur interne".into()))
            }
            "oidc" => {
                let (issuer, client_id) = oidc.clone().unwrap();
                match browser_sign_in(parent, server, &issuer, &client_id).await {
                    Some(result) => result,
                    None => continue,
                }
            }
            _ => return None,
        };
        match result {
            Ok(settings) => return Some(settings),
            Err(error) => message = format!("{verified}\n\n{error}"),
        }
    }
}

/// Waits for the browser sign-in; `None` when cancelled.
async fn browser_sign_in(parent: &gtk::Widget, server: &str, issuer: &str, client_id: &str) -> Option<Result<Settings, String>> {
    let (sender, receiver) = async_channel::bounded::<Option<Result<Settings, String>>>(2);
    let waiting = adw::AlertDialog::new(Some("Connexion dans le navigateur"), Some("Terminez la connexion dans la page qui vient de s'ouvrir, puis revenez ici."));
    waiting.add_response("cancel", "Annuler");
    let cancel = sender.clone();
    waiting.connect_response(None, move |_, _| {
        let _ = cancel.try_send(None);
    });
    let (server, issuer, client_id) = (server.to_owned(), issuer.to_owned(), client_id.to_owned());
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || api::oidc_login(&server, &issuer, &client_id)).await.unwrap_or_else(|_| Err("erreur interne".into()));
        let _ = sender.try_send(Some(result));
    });
    waiting.present(Some(parent));
    let result = receiver.recv().await.ok().flatten();
    waiting.force_close();
    result
}

/// The account's password lost or changed: ask once, the server keeps it.
pub fn ask_password(account: Account) {
    if !ui().prompting.borrow_mut().insert(account.id.clone()) {
        return;
    }
    glib::spawn_future_local(async move {
        let ui = crate::ui();
        let dialog = adw::AlertDialog::new(
            Some("Mot de passe requis"),
            Some(&format!("Open Mailbox n'arrive pas à se connecter à {}. Saisissez son mot de passe.", account.email)),
        );
        let entry = gtk::PasswordEntry::builder().show_peek_icon(true).activates_default(true).build();
        dialog.set_extra_child(Some(&entry));
        dialog.add_response("cancel", "Plus tard");
        dialog.add_response("save", "Enregistrer");
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("save"));
        if dialog.choose_future(Some(&ui.window)).await == "save" {
            match rpc::<()>("updatePassword", json!([account.id, entry.text().as_str()])).await {
                Ok(()) => {
                    toast("Mot de passe enregistré");
                    let _ = rpc::<()>("syncNow", json!([account.id])).await;
                }
                Err(error) => toast(&error),
            }
        }
        ui.prompting.borrow_mut().remove(&account.id);
    });
}

fn security_row(title: &str) -> adw::ComboRow {
    adw::ComboRow::builder().title(title).model(&gtk::StringList::new(&["SSL/TLS", "STARTTLS"])).build()
}

fn endpoint(host: &adw::EntryRow, port: &adw::EntryRow, security: &adw::ComboRow) -> Option<ServerEndpoint> {
    Some(ServerEndpoint {
        host: host.text().trim().to_owned(),
        port: port.text().trim().parse().ok()?,
        security: if security.selected() == 1 { Security::StartTls } else { Security::Tls },
    })
}

fn fill(host: &adw::EntryRow, port: &adw::EntryRow, security: &adw::ComboRow, endpoint: &ServerEndpoint) {
    host.set_text(&endpoint.host);
    port.set_text(&endpoint.port.to_string());
    security.set_selected(if matches!(endpoint.security, Security::StartTls) { 1 } else { 0 });
}

const IMAP_HINT: &str = "IMAP laisse vos mails chez votre fournisseur, identiques sur tous vos appareils.";
const POP3_HINT: &str = "POP3 télécharge votre boîte de réception dans Open Mailbox. Dossiers, marques et déplacements ne sont pas renvoyés au fournisseur.";

/// Address and password; servers detected (`discover`), editable before adding.
pub fn add_account(window: &adw::ApplicationWindow) {
    let dialog = adw::Dialog::builder().title("Ajouter un compte").content_width(480).content_height(640).build();
    let toasts = adw::ToastOverlay::new();
    let page = adw::PreferencesPage::new();
    let identity = adw::PreferencesGroup::builder().description("Le mot de passe reste dans Open Mailbox (sur cet ordinateur ou sur votre serveur).").build();
    let email = adw::EntryRow::builder().title("Adresse e-mail").build();
    let name = adw::EntryRow::builder().title("Nom affiché").build();
    let password = adw::PasswordEntryRow::builder().title("Mot de passe").build();
    identity.add(&email);
    identity.add(&name);
    identity.add(&password);
    let servers = adw::PreferencesGroup::builder().title("Serveurs").visible(false).build();
    let username = adw::EntryRow::builder().title("Identifiant").build();
    let imap_host = adw::EntryRow::builder().title("Serveur IMAP").build();
    let imap_port = adw::EntryRow::builder().title("Port IMAP").build();
    let imap_security = security_row("Sécurité IMAP");
    let smtp_host = adw::EntryRow::builder().title("Serveur SMTP").build();
    let smtp_port = adw::EntryRow::builder().title("Port SMTP").build();
    let smtp_security = security_row("Sécurité SMTP");
    for row in [username.upcast_ref::<gtk::Widget>(), imap_host.upcast_ref(), imap_port.upcast_ref(), imap_security.upcast_ref(), smtp_host.upcast_ref(), smtp_port.upcast_ref(), smtp_security.upcast_ref()] {
        servers.add(row);
    }
    // Receiving with POP3: the incoming rows above then describe the POP3 server.
    let receiving = adw::PreferencesGroup::builder().title("Réception").description(IMAP_HINT).visible(false).build();
    let mode = adw::ComboRow::builder().title("Protocole").model(&gtk::StringList::new(&["IMAP", "POP3"])).build();
    let leave = adw::SwitchRow::builder().title("Laisser les messages sur le serveur").visible(false).build();
    receiving.add(&mode);
    receiving.add(&leave);
    let discovered: Rc<RefCell<Option<ServerConfig>>> = Rc::default();
    {
        let (receiving, leave, discovered) = (receiving.clone(), leave.clone(), discovered.clone());
        let (imap_host, imap_port, imap_security) = (imap_host.clone(), imap_port.clone(), imap_security.clone());
        mode.connect_selected_notify(move |mode| {
            let pop3 = mode.selected() == 1;
            let (protocol, hint) = if pop3 { ("POP3", POP3_HINT) } else { ("IMAP", IMAP_HINT) };
            receiving.set_description(Some(hint));
            leave.set_visible(pop3);
            imap_host.set_title(&format!("Serveur {protocol}"));
            imap_port.set_title(&format!("Port {protocol}"));
            imap_security.set_title(&format!("Sécurité {protocol}"));
            let known = discovered.borrow().as_ref().and_then(|config| if pop3 { config.pop3.clone() } else { Some(config.imap.clone()) });
            // As mobile's otherIncoming: unknown → pop./imap. on the same domain, implicit TLS.
            let other = known.unwrap_or_else(|| {
                let current = imap_host.text();
                let domain = ["imap.", "pop3.", "pop."].iter().find_map(|prefix| current.strip_prefix(prefix)).unwrap_or(&current).to_owned();
                let prefix = if pop3 { "pop" } else { "imap" };
                ServerEndpoint {
                    host: if domain.is_empty() { String::new() } else { format!("{prefix}.{domain}") },
                    port: if pop3 { 995 } else { 993 },
                    security: Security::Tls,
                }
            });
            fill(&imap_host, &imap_port, &imap_security, &other);
        });
    }
    let button = gtk::Button::builder().label("Continuer").css_classes(["suggested-action", "pill"]).halign(gtk::Align::Center).margin_top(12).build();
    let actions = adw::PreferencesGroup::new();
    actions.add(&button);
    page.add(&identity);
    page.add(&receiving);
    page.add(&servers);
    page.add(&actions);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&page));
    toasts.set_child(Some(&view));
    dialog.set_child(Some(&toasts));

    let close = dialog.clone();
    button.connect_clicked(move |button| {
        let address = email.text().trim().to_owned();
        if !address.contains('@') {
            toasts.add_toast(adw::Toast::new("Adresse e-mail invalide"));
            return;
        }
        button.set_sensitive(false);
        let (button, toasts, close) = (button.clone(), toasts.clone(), close.clone());
        let (name, password, servers, username) = (name.clone(), password.clone(), servers.clone(), username.clone());
        let (receiving, mode, leave, discovered) = (receiving.clone(), mode.clone(), leave.clone(), discovered.clone());
        let (imap_host, imap_port, imap_security) = (imap_host.clone(), imap_port.clone(), imap_security.clone());
        let (smtp_host, smtp_port, smtp_security) = (smtp_host.clone(), smtp_port.clone(), smtp_security.clone());
        glib::spawn_future_local(async move {
            if !servers.is_visible() {
                match rpc::<ServerConfig>("discover", json!([address])).await {
                    Ok(config) => {
                        fill(&imap_host, &imap_port, &imap_security, &config.imap);
                        fill(&smtp_host, &smtp_port, &smtp_security, &config.smtp);
                        username.set_text(&config.username);
                        discovered.replace(Some(config));
                    }
                    Err(_) => {
                        username.set_text(&address);
                        toasts.add_toast(adw::Toast::new("Serveurs non trouvés : saisissez-les"));
                    }
                }
                servers.set_visible(true);
                receiving.set_visible(true);
                button.set_label("Ajouter le compte");
                button.set_sensitive(true);
                return;
            }
            let (Some(imap), Some(smtp)) = (endpoint(&imap_host, &imap_port, &imap_security), endpoint(&smtp_host, &smtp_port, &smtp_security)) else {
                toasts.add_toast(adw::Toast::new("Port invalide"));
                button.set_sensitive(true);
                return;
            };
            let display_name = name.text().trim().to_owned();
            let config = AccountConfig {
                display_name: if display_name.is_empty() { address.clone() } else { display_name },
                email: address,
                username: username.text().trim().to_owned(),
                imap,
                smtp,
            };
            let pop3 = (mode.selected() == 1).then(|| Pop3Options { leave_on_server: leave.is_active() });
            match rpc::<Account>("addAccount", json!([config, password.text().as_str(), pop3])).await {
                Ok(account) => {
                    close.close();
                    toast(&format!("{} ajouté", account.email));
                    refresh_sidebar().await;
                    let _ = rpc::<()>("syncNow", json!([account.id])).await;
                }
                Err(error) => {
                    toasts.add_toast(adw::Toast::builder().title(format!("Ajout impossible : {error}")).timeout(6).build());
                    button.set_sensitive(true);
                }
            }
        });
    });
    dialog.present(Some(window));
}

fn passphrase_entry(placeholder: &str) -> gtk::PasswordEntry {
    gtk::PasswordEntry::builder().placeholder_text(placeholder).show_peek_icon(true).activates_default(true).build()
}

/// A new passphrase, typed twice; `None` when cancelled. `keyring`: also asks whether the
/// session keyring may unlock (the answer is the `bool`).
async fn new_passphrase(parent: &gtk::Widget, heading: &str, body: &str, accept: &str, cancel: &str, keyring: bool) -> Option<(Zeroizing<String>, bool)> {
    let mut message = body.to_owned();
    loop {
        let dialog = adw::AlertDialog::new(Some(heading), Some(&message));
        let (first, second) = (passphrase_entry("Phrase de passe"), passphrase_entry("Confirmation"));
        first.connect_map(|entry| {
            entry.grab_focus();
        });
        let remember = gtk::CheckButton::builder().label("Déverrouiller automatiquement avec le trousseau de la session").active(true).visible(keyring).build();
        let fields = gtk::Box::new(gtk::Orientation::Vertical, 8);
        fields.append(&first);
        fields.append(&second);
        fields.append(&remember);
        dialog.set_extra_child(Some(&fields));
        dialog.add_response("cancel", cancel);
        dialog.add_response("ok", accept);
        dialog.set_response_appearance("ok", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("ok"));
        dialog.set_close_response("cancel");
        if dialog.choose_future(Some(parent)).await != "ok" {
            return None;
        }
        if first.text() != second.text() {
            message = "Les deux phrases de passe sont différentes.".into();
        } else if first.text().chars().count() < vault::MIN_PASSPHRASE {
            message = format!("La phrase de passe doit faire au moins {} caractères.", vault::MIN_PASSPHRASE);
        } else {
            return Some((Zeroizing::new(first.text().to_string()), remember.is_active()));
        }
    }
}

/// The vault of "Sur cet ordinateur" (encryption turned on): the keyring, else the passphrase.
/// `None`: the user quit.
pub async fn unlock_vault(parent: &gtk::Widget) -> Option<mail_crypto::Vault> {
    let dir = api::data_dir();
    let keyring_dir = dir.clone();
    if let Ok(Some(vault)) = gio::spawn_blocking(move || vault::unlock_with_keyring(&keyring_dir)).await {
        return Some(vault);
    }
    let recovery = vault::has_recovery(&dir);
    let mut message = "Saisissez la phrase de passe qui protège vos mails sur cet ordinateur.".to_owned();
    loop {
        let dialog = adw::AlertDialog::new(Some("Déverrouiller Open Mailbox"), Some(&message));
        let entry = passphrase_entry("Phrase de passe");
        entry.connect_map(|entry| {
            entry.grab_focus();
        });
        dialog.set_extra_child(Some(&entry));
        dialog.add_response("quit", "Quitter");
        if recovery {
            dialog.add_response("words", "Déverrouiller avec les 24 mots");
        }
        dialog.add_response("unlock", "Déverrouiller");
        dialog.set_response_appearance("unlock", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("unlock"));
        dialog.set_close_response("quit");
        let response = dialog.choose_future(Some(parent)).await;
        let dir = dir.clone();
        let opened = match response.as_str() {
            "unlock" => {
                let passphrase = Zeroizing::new(entry.text().to_string());
                gio::spawn_blocking(move || vault::unlock(&dir, &mail_crypto::Unlock::Passphrase(&passphrase))).await
            }
            "words" => {
                let Some(words) = ask_words(parent).await else { continue };
                match gio::spawn_blocking(move || vault::unlock_with_words(&dir, &words)).await {
                    Ok(Ok(vault)) => return replace_forgotten_passphrase(parent, vault).await,
                    other => other,
                }
            }
            _ => return None,
        };
        match opened {
            Ok(Ok(vault)) => return Some(vault),
            Ok(Err(error)) => message = error,
            Err(_) => return None,
        }
    }
}

/// The 24 recovery words, normalized; `None` when cancelled.
async fn ask_words(parent: &gtk::Widget) -> Option<Zeroizing<String>> {
    let dialog = adw::AlertDialog::new(Some("Déverrouiller avec les 24 mots"), Some("Saisissez les 24 mots notés à l'activation du chiffrement, séparés par des espaces."));
    let entry = gtk::PasswordEntry::builder().show_peek_icon(true).activates_default(true).build();
    dialog.set_extra_child(Some(&entry));
    dialog.add_response("cancel", "Annuler");
    dialog.add_response("ok", "Déverrouiller");
    dialog.set_response_appearance("ok", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("ok"));
    dialog.set_close_response("cancel");
    if dialog.choose_future(Some(parent)).await != "ok" {
        return None;
    }
    let typed = Zeroizing::new(entry.text().to_string());
    Some(Zeroizing::new(typed.split_whitespace().map(str::to_lowercase).collect::<Vec<_>>().join(" ")))
}

/// Opened with the 24 words: the forgotten passphrase is replaced (optional; the vault stays open).
async fn replace_forgotten_passphrase(parent: &gtk::Widget, mut vault: mail_crypto::Vault) -> Option<mail_crypto::Vault> {
    let Some((new, _)) = new_passphrase(parent, "Nouvelle phrase de passe", "Choisissez la phrase de passe qui remplace celle oubliée.", "Changer", "Plus tard", false).await else {
        return Some(vault);
    };
    let changed = gio::spawn_blocking(move || {
        let result = vault::change_passphrase(&api::data_dir(), &mut vault, &new);
        (vault, result)
    })
    .await;
    match changed {
        Ok((vault, Ok(()))) => Some(vault),
        Ok((vault, Err(error))) => {
            alert(parent, "Phrase de passe inchangée", &error).await;
            Some(vault)
        }
        Err(_) => None,
    }
}

/// Encryption is opt-in: passphrase (+ keyring), then a restart opens the database encrypted.
async fn enable_encryption(parent: &gtk::Widget) {
    let body = format!(
        "Vos mails et vos mots de passe seront chiffrés sur cet ordinateur, avec une phrase de passe d'au moins {} caractères. Notez-la : sans elle (ni le trousseau), personne ne peut les relire ici.\n\n\
         IMAP laisse aussi vos mails chez votre fournisseur : il peut les lire, et c'est ce qui permet de les retrouver sur vos autres appareils. \
         POP les télécharge puis les supprime du serveur : ils n'existent plus que dans la base chiffrée de cet ordinateur. \
         Le mode se choisit pour chaque compte, à son ajout (Réception).",
        vault::MIN_PASSPHRASE
    );
    let Some((passphrase, keyring)) = new_passphrase(parent, "Chiffrer vos mails", &body, "Chiffrer", "Annuler", true).await else { return };
    let seed = match mail_crypto::random_key() {
        Ok(seed) => seed,
        Err(error) => return alert(parent, "Chiffrement impossible", &error.to_string()).await,
    };
    let noted = crate::devices::show_words(
        parent,
        &mail_crypto::seed_to_words(&seed),
        "Notez-les sur papier et gardez-les en lieu sûr : si vous oubliez la phrase de passe, ils déverrouillent vos mails sur cet ordinateur. Ils ne seront plus affichés.",
        true,
    )
    .await;
    let dir = api::data_dir();
    let created = gio::spawn_blocking(move || {
        let mut vault = vault::create(&dir, &passphrase, noted.then_some(&*seed))?;
        // Without a keyring, the passphrase is asked at each launch.
        if keyring {
            let _ = vault::set_keyring(&dir, &mut vault, true);
        }
        Ok::<_, String>(())
    })
    .await
    .unwrap_or_else(|_| Err("erreur interne".into()));
    match created {
        Ok(()) => {
            alert(parent, "Chiffrement activé", "Open Mailbox redémarre pour chiffrer vos mails.").await;
            crate::restart(&ui().app);
        }
        Err(error) => alert(parent, "Chiffrement impossible", &error).await,
    }
}

/// Runs `change` on the open vault off the main thread.
async fn with_vault(change: impl FnOnce(&std::path::Path, &mut mail_crypto::Vault) -> Result<(), String> + Send + 'static) -> Result<(), String> {
    gio::spawn_blocking(move || {
        let mut vault = vault::OPEN.get().ok_or("coffre fermé")?.lock().unwrap();
        change(&api::data_dir(), &mut vault)
    })
    .await
    .unwrap_or_else(|_| Err("erreur interne".into()))
}

/// Accounts, where the mail lives and, on this computer, the vault.
pub fn preferences(window: &adw::ApplicationWindow) -> adw::PreferencesDialog {
    let dialog = adw::PreferencesDialog::new();
    let general = adw::PreferencesPage::builder().title("Général").icon_name("preferences-system-symbolic").build();
    let accounts = ui().accounts.borrow().clone();
    for account in accounts {
        let group = adw::PreferencesGroup::builder().title(&account.email).build();
        let name = adw::EntryRow::builder().title("Nom affiché").text(&account.display_name).show_apply_button(true).build();
        let id = account.id.clone();
        name.connect_apply(move |row| {
            let (id, name) = (id.clone(), row.text().to_string());
            glib::spawn_future_local(async move {
                match rpc::<()>("renameAccount", json!([id, name])).await {
                    Ok(()) => refresh_sidebar().await,
                    Err(error) => toast(&error),
                }
            });
        });
        group.add(&name);
        let incoming = match &account.pop3 {
            Some(pop3) => adw::ActionRow::builder()
                .title("Réception (POP3)")
                .subtitle(format!("{} · {}", account.imap.host, if pop3.leave_on_server { "laissés sur le serveur" } else { "supprimés du serveur une fois téléchargés" }))
                .build(),
            None => adw::ActionRow::builder().title("Réception (IMAP)").subtitle(&account.imap.host).build(),
        };
        group.add(&incoming);
        let password = adw::ActionRow::builder().title("Mot de passe").subtitle("Gardé chiffré par Open Mailbox").build();
        let change = gtk::Button::builder().label("Changer…").valign(gtk::Align::Center).build();
        let target = account.clone();
        change.connect_clicked(move |_| ask_password(target.clone()));
        password.add_suffix(&change);
        group.add(&password);
        let remove = adw::ActionRow::builder().title("Retirer le compte d'Open Mailbox").build();
        let button = gtk::Button::builder().label("Supprimer…").valign(gtk::Align::Center).css_classes(["destructive-action"]).build();
        remove.add_suffix(&button);
        let (parent, target) = (dialog.clone(), account.clone());
        button.connect_clicked(move |_| {
            let (parent, account) = (parent.clone(), target.clone());
            glib::spawn_future_local(async move {
                let confirm = adw::AlertDialog::new(
                    Some(&format!("Supprimer {} ?", account.email)),
                    Some("Ses mails sont retirés de cet ordinateur ou du serveur Open Mailbox. Ils restent dans la boîte mail elle-même."),
                );
                confirm.add_response("cancel", "Annuler");
                confirm.add_response("remove", "Supprimer");
                confirm.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
                confirm.set_close_response("cancel");
                if confirm.choose_future(Some(&parent)).await == "remove" {
                    match rpc::<()>("removeAccount", json!([account.id])).await {
                        Ok(()) => {
                            parent.close();
                            refresh_sidebar().await;
                        }
                        Err(error) => toast(&error),
                    }
                }
            });
        });
        group.add(&remove);
        general.add(&group);
    }
    let more = adw::PreferencesGroup::new();
    let add = adw::ActionRow::builder().title("Ajouter un compte…").activatable(true).build();
    add.add_prefix(&gtk::Image::from_icon_name("list-add-symbolic"));
    let (parent, main) = (dialog.clone(), window.clone());
    add.connect_activated(move |_| {
        parent.close();
        add_account(&main);
    });
    more.add(&add);
    general.add(&more);
    let storage = adw::PreferencesGroup::builder().title("Stockage").build();
    let place = Settings::load().unwrap_or_default().server.map(|server| format!("Serveur {}", host(&server))).unwrap_or_else(|| "Sur cet ordinateur".into());
    let mode = adw::ActionRow::builder().title("Où sont mes mails").subtitle(&place).build();
    let change = gtk::Button::builder().label("Changer…").valign(gtk::Align::Center).build();
    let (parent, main) = (dialog.clone(), window.clone());
    change.connect_clicked(move |_| {
        parent.close();
        let _ = WidgetExt::activate_action(&main, "win.mode", None);
    });
    mode.add_suffix(&change);
    storage.add(&mode);
    general.add(&storage);
    dialog.add(&general);

    if !crate::client().is_remote() && vault::OPEN.get().is_none() {
        let security = adw::PreferencesPage::builder().title("Sécurité").icon_name("channel-secure-symbolic").build();
        let group = adw::PreferencesGroup::builder()
            .title("Chiffrement")
            .description("Vos mails et vos mots de passe sont stockés sans phrase de passe sur cet ordinateur.")
            .build();
        let row = adw::ActionRow::builder().title("Chiffrer les mails sur cet ordinateur").subtitle("Phrase de passe, trousseau en option").build();
        let enable = gtk::Button::builder().label("Activer…").valign(gtk::Align::Center).build();
        let parent = dialog.clone();
        enable.connect_clicked(move |_| {
            let parent = parent.clone();
            glib::spawn_future_local(async move { enable_encryption(parent.upcast_ref()).await });
        });
        row.add_suffix(&enable);
        group.add(&row);
        security.add(&group);
        dialog.add(&security);
    }
    if vault::OPEN.get().is_some() {
        let security = adw::PreferencesPage::builder().title("Sécurité").icon_name("channel-secure-symbolic").build();
        let group = adw::PreferencesGroup::builder()
            .title("Chiffrement")
            .description("Vos mails et vos mots de passe sont chiffrés sur cet ordinateur.")
            .build();
        let passphrase = adw::ActionRow::builder().title("Phrase de passe").build();
        let change = gtk::Button::builder().label("Changer…").valign(gtk::Align::Center).build();
        let parent = dialog.clone();
        change.connect_clicked(move |_| {
            let parent = parent.clone();
            glib::spawn_future_local(async move {
                let Some((new, _)) = new_passphrase(parent.upcast_ref(), "Nouvelle phrase de passe", "Elle remplace l'ancienne pour déverrouiller vos mails.", "Changer", "Annuler", false).await else {
                    return;
                };
                match with_vault(move |dir, vault| vault::change_passphrase(dir, vault, &new)).await {
                    Ok(()) => toast("Phrase de passe changée"),
                    Err(error) => toast(&error),
                }
            });
        });
        passphrase.add_suffix(&change);
        group.add(&passphrase);
        let keyring = adw::SwitchRow::builder()
            .title("Déverrouiller avec le trousseau")
            .subtitle("Sans phrase de passe à l'ouverture de votre session")
            .active(vault::OPEN.get().is_some_and(|open| vault::uses_keyring(&open.lock().unwrap())))
            .build();
        keyring.connect_active_notify(|row| {
            let (row, on) = (row.clone(), row.is_active());
            glib::spawn_future_local(async move {
                if let Err(error) = with_vault(move |dir, vault| vault::set_keyring(dir, vault, on)).await {
                    toast(&error);
                    row.set_active(!on);
                }
            });
        });
        group.add(&keyring);
        let disable = adw::ActionRow::builder().title("Désactiver le chiffrement").build();
        let button = gtk::Button::builder().label("Désactiver…").valign(gtk::Align::Center).build();
        let parent = dialog.clone();
        button.connect_clicked(move |_| {
            let parent = parent.clone();
            glib::spawn_future_local(async move {
                let confirm = adw::AlertDialog::new(
                    Some("Désactiver le chiffrement ?"),
                    Some("Open Mailbox redémarre et déchiffre vos mails et vos mots de passe : ils seront stockés sans phrase de passe sur cet ordinateur. En cas d'erreur, ils restent chiffrés."),
                );
                confirm.add_response("cancel", "Annuler");
                confirm.add_response("disable", "Désactiver et redémarrer");
                confirm.set_response_appearance("disable", adw::ResponseAppearance::Destructive);
                confirm.set_close_response("cancel");
                if confirm.choose_future(Some(&parent)).await != "disable" {
                    return;
                }
                match vault::request_disable(&api::data_dir()) {
                    Ok(()) => crate::restart(&ui().app),
                    Err(error) => toast(&error),
                }
            });
        });
        disable.add_suffix(&button);
        group.add(&disable);
        security.add(&group);
        dialog.add(&security);
    }
    dialog.add(&crate::devices::page());
    dialog.present(Some(window));
    dialog
}
