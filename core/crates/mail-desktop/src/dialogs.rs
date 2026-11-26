//! Where the mail lives (this computer or a server), signing in, adding an account, passwords.

use adw::prelude::*;
use gtk::{gio, glib};
use mail_ffi::{Account, AccountConfig, Security, ServerConfig, ServerEndpoint};
use serde_json::json;

use crate::api::{self, Settings};
use crate::{refresh_sidebar, rpc, toast, ui};

fn host(url: &str) -> String {
    url::Url::parse(url).ok().and_then(|url| url.host_str().map(str::to_owned)).unwrap_or_else(|| url.to_owned())
}

async fn alert(parent: &gtk::Widget, heading: &str, body: &str) {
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
    let oidc = match gio::spawn_blocking(move || api::auth_config(&address)).await {
        Ok(Ok(oidc)) => oidc,
        Ok(Err(error)) => {
            alert(parent, "Serveur injoignable", &error).await;
            return None;
        }
        Err(_) => return None,
    };
    let mut message = format!("Votre compte sur {}.", host(server));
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
        dialog.set_extra_child(Some(&fields));
        dialog.add_response("cancel", "Annuler");
        if let Some((issuer, _)) = &oidc {
            dialog.add_response("oidc", &format!("Se connecter avec {}", host(issuer)));
        }
        dialog.add_response("password", "Se connecter");
        dialog.set_response_appearance("password", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("password"));
        dialog.set_close_response("cancel");
        let result = match dialog.choose_future(Some(parent)).await.as_str() {
            "password" => {
                last_username = username.text().to_string();
                let (server, username, password) = (server.to_owned(), username.text().to_string(), password.text().to_string());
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
            Err(error) => message = error,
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
    let button = gtk::Button::builder().label("Continuer").css_classes(["suggested-action", "pill"]).halign(gtk::Align::Center).margin_top(12).build();
    let actions = adw::PreferencesGroup::new();
    actions.add(&button);
    page.add(&identity);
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
        let (imap_host, imap_port, imap_security) = (imap_host.clone(), imap_port.clone(), imap_security.clone());
        let (smtp_host, smtp_port, smtp_security) = (smtp_host.clone(), smtp_port.clone(), smtp_security.clone());
        glib::spawn_future_local(async move {
            if !servers.is_visible() {
                match rpc::<ServerConfig>("discover", json!([address])).await {
                    Ok(config) => {
                        fill(&imap_host, &imap_port, &imap_security, &config.imap);
                        fill(&smtp_host, &smtp_port, &smtp_security, &config.smtp);
                        username.set_text(&config.username);
                    }
                    Err(_) => {
                        username.set_text(&address);
                        toasts.add_toast(adw::Toast::new("Serveurs non trouvés : saisissez-les"));
                    }
                }
                servers.set_visible(true);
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
            match rpc::<Account>("addAccount", json!([config, password.text().as_str()])).await {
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
