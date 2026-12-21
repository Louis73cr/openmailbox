//! Where the mail lives (this computer or a server), signing in, the vault, adding an account,
//! passwords, preferences.

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use std::cell::RefCell;
use std::rc::Rc;

use mail_ffi::{Account, AccountConfig, Pop3Options, Security, ServerConfig, ServerEndpoint};
use serde_json::json;
use zeroize::Zeroizing;

use crate::api::{self, Settings};
use crate::backends::Backend;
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
    if Settings::without_secrets().is_some() && !signed_out {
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
        // Over the settings window when asked from there.
        let parent: gtk::Widget = crate::settings::window().map_or_else(|| ui.window.clone().upcast(), |w| w.upcast());
        if dialog.choose_future(Some(&parent)).await == "save" {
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

/// A provider of the web app's list (src/features/accounts/providers.ts).
struct Provider {
    id: &'static str,
    name: &'static str,
    logo: Option<&'static [u8]>,
    /// `(imap, smtp, smtp port, pop3)`; `None`: found from the address (`discover`).
    servers: Option<(&'static str, &'static str, u16, Option<&'static str>)>,
    /// Only app passwords work in mail apps: where to make one.
    app_password: Option<&'static str>,
    /// The servers differ between customers (OVHcloud's bigger offers): shown to edit.
    editable: bool,
}

const fn provider(id: &'static str, name: &'static str, logo: Option<&'static [u8]>, servers: Option<(&'static str, &'static str, u16, Option<&'static str>)>) -> Provider {
    Provider { id, name, logo, servers, app_password: None, editable: false }
}

const PROVIDERS: &[Provider] = &[
    Provider {
        app_password: Some("https://support.google.com/accounts/answer/185833"),
        ..provider("gmail", "Google", Some(include_bytes!("brands/gmail.svg")), Some(("imap.gmail.com", "smtp.gmail.com", 465, None)))
    },
    Provider {
        app_password: Some("https://support.apple.com/102654"),
        ..provider("icloud", "iCloud", Some(include_bytes!("brands/icloud.svg")), Some(("imap.mail.me.com", "smtp.mail.me.com", 587, None)))
    },
    // ponytail: password sign-in only, as on the web; Microsoft mostly refuses it until OAuth.
    provider(
        "microsoft",
        "Microsoft",
        Some(include_bytes!("brands/microsoft.svg")),
        Some(("outlook.office365.com", "smtp-mail.outlook.com", 587, Some("outlook.office365.com"))),
    ),
    provider("ovhcloud", "OVHcloud", Some(include_bytes!("brands/ovhcloud.svg")), None),
    provider("ionos", "IONOS", Some(include_bytes!("brands/ionos.svg")), Some(("imap.ionos.fr", "smtp.ionos.fr", 465, None))),
    Provider {
        app_password: Some("https://help.yahoo.com/kb/SLN15241.html"),
        ..provider("yahoo", "Yahoo", Some(include_bytes!("brands/yahoo.svg")), Some(("imap.mail.yahoo.com", "smtp.mail.yahoo.com", 465, None)))
    },
    provider("other", "Autre", None, None),
];

const OVH_LOGO: Option<&[u8]> = Some(include_bytes!("brands/ovhcloud.svg"));
const OVH_OFFERS: &[Provider] = &[
    provider("mxplan", "MX Plan", OVH_LOGO, Some(("ssl0.ovh.net", "ssl0.ovh.net", 465, Some("ssl0.ovh.net")))),
    Provider { editable: true, ..provider("emailpro", "Email Pro", OVH_LOGO, Some(("pro1.mail.ovh.net", "pro1.mail.ovh.net", 587, Some("pro1.mail.ovh.net")))) },
    Provider { editable: true, ..provider("exchange", "Hosted Exchange", OVH_LOGO, Some(("ex5.mail.ovh.net", "ex5.mail.ovh.net", 587, Some("ex5.mail.ovh.net")))) },
    Provider { editable: true, ..provider("zimbra", "Zimbra", OVH_LOGO, Some(("imap.mail.ovh.net", "smtp.mail.ovh.net", 465, Some("pop.mail.ovh.net")))) },
];

impl Provider {
    fn config(&self) -> Option<ServerConfig> {
        let (imap, smtp, smtp_port, pop3) = self.servers?;
        let tls = |host: &str, port| ServerEndpoint { host: host.into(), port, security: Security::Tls };
        Some(ServerConfig {
            imap: tls(imap, 993),
            smtp: ServerEndpoint { security: if smtp_port == 587 { Security::StartTls } else { Security::Tls }, ..tls(smtp, smtp_port) },
            pop3: pop3.map(|host| tls(host, 995)),
            username: String::new(),
        })
    }

    /// The tile shown before the name: the brand's mark, else a server.
    fn mark(&self) -> gtk::Widget {
        let texture = self.logo.and_then(|svg| gdk::Texture::from_bytes(&glib::Bytes::from_static(svg)).ok());
        match texture {
            Some(texture) => gtk::Image::builder().paintable(&texture).pixel_size(32).build().upcast(),
            None => gtk::Image::builder().icon_name("network-server-symbolic").pixel_size(20).width_request(32).css_classes(["omb-provider-tile"]).build().upcast(),
        }
    }
}

/// A list of providers to pick from, as a page.
fn provider_page(title: &str, footer: &str, providers: &'static [Provider], pick: Rc<dyn Fn(&'static Provider)>) -> adw::NavigationPage {
    let group = adw::PreferencesGroup::builder().description(footer).build();
    for provider in providers {
        let row = adw::ActionRow::builder().title(provider.name).activatable(true).build();
        if provider.id == "other" {
            row.set_subtitle("IMAP et SMTP");
        }
        row.add_prefix(&provider.mark());
        row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let pick = pick.clone();
        row.connect_activated(move |_| pick(provider));
        group.add(&row);
    }
    let page = adw::PreferencesPage::new();
    page.add(&group);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&page));
    adw::NavigationPage::builder().title(title).child(&view).build()
}

/// As on the web: the provider first, then the address and password; servers known or detected
/// (`discover`), editable before adding. Signed in to a server, the account can also stay here.
pub fn add_account(window: &adw::ApplicationWindow) {
    let dialog = adw::Dialog::builder().title("Ajouter un compte").content_width(480).content_height(640).build();
    let navigation = adw::NavigationView::new();
    let pick: Rc<dyn Fn(&'static Provider)> = {
        let (navigation, dialog, window) = (navigation.clone(), dialog.clone(), window.clone());
        Rc::new(move |provider: &'static Provider| {
            if provider.id == "ovhcloud" {
                let (stack, dialog, window) = (navigation.clone(), dialog.clone(), window.clone());
                let offer: Rc<dyn Fn(&'static Provider)> = Rc::new(move |offer| stack.push(&account_form(&window, &dialog, offer)));
                let hint = "L'offre est indiquée dans l'espace client OVHcloud, rubrique Web Cloud, E-mails.";
                navigation.push(&provider_page("Votre offre OVHcloud", hint, OVH_OFFERS, offer));
            } else {
                navigation.push(&account_form(&window, &dialog, provider));
            }
        })
    };
    navigation.add(&provider_page("Ajouter un compte", "Tout compte IMAP et SMTP peut être ajouté avec Autre.", PROVIDERS, pick));
    dialog.set_child(Some(&navigation));
    dialog.present(Some(window));
}

/// The sign-in page of one provider.
fn account_form(window: &adw::ApplicationWindow, dialog: &adw::Dialog, provider: &'static Provider) -> adw::NavigationPage {
    let title = match provider.id {
        "other" => "Compte de messagerie".to_owned(),
        _ if OVH_OFFERS.iter().any(|offer| offer.id == provider.id) => "Compte OVHcloud".to_owned(),
        _ => format!("Compte {}", provider.name),
    };
    let toasts = adw::ToastOverlay::new();
    let page = adw::PreferencesPage::new();
    let remote = crate::client().is_remote();
    let privacy = if remote {
        "Votre mot de passe reste dans Open Mailbox, à l'endroit choisi ci-dessous, et n'est envoyé qu'à vos serveurs de messagerie."
    } else {
        "Votre mot de passe reste sur cet ordinateur et n'est envoyé qu'à vos serveurs de messagerie."
    };
    let identity = adw::PreferencesGroup::builder().description(privacy).build();
    let email = adw::EntryRow::builder().title("Adresse e-mail").build();
    let name = adw::EntryRow::builder().title("Nom (affiché aux destinataires)").build();
    let password = adw::PasswordEntryRow::builder().title(if provider.app_password.is_some() { "Mot de passe d'application" } else { "Mot de passe" }).build();
    identity.add(&email);
    identity.add(&name);
    identity.add(&password);
    let help = provider.app_password.map(|link| {
        let group = adw::PreferencesGroup::builder()
            .description(format!("{} n'accepte que les mots de passe d'application dans les applications de messagerie.", provider.name))
            .build();
        let row = adw::ActionRow::builder().title("Créer un mot de passe d'application").activatable(true).build();
        row.add_suffix(&gtk::Image::from_icon_name("adw-external-link-symbolic"));
        row.connect_activated(move |_| api::open_externally(link));
        group.add(&row);
        group
    });
    // Signed in to a server: where the account (and its password) is kept.
    let storage = adw::PreferencesGroup::builder().title("Emplacement").visible(remote).build();
    let place = adw::ComboRow::builder()
        .title("Garder le compte")
        .model(&gtk::StringList::new(&["Sur le serveur Open Mailbox", "Sur cet ordinateur"]))
        .build();
    let server_name = api::Settings::without_secrets().unwrap_or_default().server.map(|server| host(&server)).unwrap_or_default();
    let describe = move |place: &adw::ComboRow| {
        place.set_subtitle(&if place.selected() == 1 {
            "Seulement sur cet ordinateur ; vos autres appareils ne le verront pas.".to_owned()
        } else {
            format!("Sur {server_name} : le même dans la version web et sur vos autres ordinateurs.")
        });
    };
    describe(&place);
    place.connect_selected_notify(describe);
    storage.add(&place);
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
    let discovered: Rc<RefCell<Option<ServerConfig>>> = Rc::new(RefCell::new(provider.config()));
    if let Some(config) = provider.config() {
        fill(&imap_host, &imap_port, &imap_security, &config.imap);
        fill(&smtp_host, &smtp_port, &smtp_security, &config.smtp);
        servers.set_visible(provider.editable);
        receiving.set_visible(provider.editable);
    }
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
    let manual = gtk::Button::builder().label("Configurer les serveurs manuellement").css_classes(["flat"]).halign(gtk::Align::Center).visible(!servers.is_visible()).build();
    {
        let (servers, receiving, username, email) = (servers.clone(), receiving.clone(), username.clone(), email.clone());
        manual.connect_clicked(move |manual| {
            if username.text().is_empty() {
                username.set_text(email.text().trim());
            }
            servers.set_visible(true);
            receiving.set_visible(true);
            manual.set_visible(false);
        });
    }
    let button = gtk::Button::builder().label("Se connecter").css_classes(["suggested-action", "pill"]).halign(gtk::Align::Center).margin_top(12).build();
    let actions = adw::PreferencesGroup::new();
    let buttons = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).build();
    buttons.append(&button);
    buttons.append(&manual);
    actions.add(&buttons);
    page.add(&identity);
    if let Some(help) = &help {
        page.add(help);
    }
    page.add(&storage);
    page.add(&receiving);
    page.add(&servers);
    page.add(&actions);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&page));
    toasts.set_child(Some(&view));

    let (close, window, page_toasts) = (dialog.clone(), window.clone(), toasts.clone());
    button.connect_clicked(move |button| {
        let address = email.text().trim().to_owned();
        if !address.contains('@') {
            toasts.add_toast(adw::Toast::new("Adresse e-mail invalide"));
            return;
        }
        if password.text().is_empty() {
            toasts.add_toast(adw::Toast::new("Saisissez le mot de passe"));
            return;
        }
        button.set_sensitive(false);
        let (button, toasts, close, window) = (button.clone(), toasts.clone(), close.clone(), window.clone());
        let (name, password, servers, username, manual) = (name.clone(), password.clone(), servers.clone(), username.clone(), manual.clone());
        let (receiving, mode, leave, discovered, place) = (receiving.clone(), mode.clone(), leave.clone(), discovered.clone(), place.clone());
        let (imap_host, imap_port, imap_security) = (imap_host.clone(), imap_port.clone(), imap_security.clone());
        let (smtp_host, smtp_port, smtp_security) = (smtp_host.clone(), smtp_port.clone(), smtp_security.clone());
        glib::spawn_future_local(async move {
            if discovered.borrow().is_none() && !servers.is_visible() {
                button.set_label("Recherche des réglages du serveur…");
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
                        servers.set_visible(true);
                        receiving.set_visible(true);
                        manual.set_visible(false);
                        button.set_label("Se connecter");
                        button.set_sensitive(true);
                        return;
                    }
                }
            }
            let (Some(imap), Some(smtp)) = (endpoint(&imap_host, &imap_port, &imap_security), endpoint(&smtp_host, &smtp_port, &smtp_security)) else {
                toasts.add_toast(adw::Toast::new("Port invalide"));
                button.set_label("Se connecter");
                button.set_sensitive(true);
                return;
            };
            button.set_label(&format!("Connexion à {}…", imap.host));
            let display_name = name.text().trim().to_owned();
            let login = username.text().trim().to_owned();
            let config = AccountConfig {
                display_name: if display_name.is_empty() { address.clone() } else { display_name },
                username: if login.is_empty() { address.clone() } else { login },
                email: address,
                imap,
                smtp,
            };
            let pop3 = (mode.selected() == 1).then(|| Pop3Options { leave_on_server: leave.is_active() });
            let here = remote && place.selected() == 1;
            let router = crate::client();
            if here && !router.has_local() {
                match crate::open_local(&window).await {
                    Some(local) => router.set_local(local),
                    None => {
                        button.set_label("Se connecter");
                        button.set_sensitive(true);
                        return;
                    }
                }
            }
            let backend = if here { Backend::Local } else { Backend::Primary };
            let args = json!([config, password.text().as_str(), pop3]);
            let added = gio::spawn_blocking(move || router.call_on::<Account>(backend, "addAccount", args)).await.unwrap_or_else(|_| Err("erreur interne".into()));
            match added {
                Ok(account) => {
                    close.close();
                    toast(&format!("{} ajouté", account.email));
                    refresh_sidebar().await;
                    let _ = rpc::<()>("syncNow", json!([account.id])).await;
                }
                Err(error) => {
                    toasts.add_toast(adw::Toast::builder().title(format!("Ajout impossible : {error}")).timeout(6).build());
                    button.set_label("Se connecter");
                    button.set_sensitive(true);
                }
            }
        });
    });
    adw::NavigationPage::builder().title(title).child(&page_toasts).build()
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
/// The settings window, on the page named `show` (accounts, servers, security, devices, ai, about).
pub fn preferences(window: &adw::ApplicationWindow, show: &str) -> adw::Window {
    // A window of its own: what the main window does meanwhile (sync, refreshes) leaves it open.
    crate::settings::close_open();
    let dialog = adw::Window::builder().title("Réglages").default_width(920).default_height(640).transient_for(window).build();
    let mut pages = vec![];
    let general = adw::PreferencesPage::builder().name("accounts").title("Comptes").icon_name("mail-unread-symbolic").build();
    // Signed in to a server: say where these accounts come from, and how to leave it.
    if let Some(server) = Settings::without_secrets().and_then(|s| s.server).filter(|_| crate::client().is_remote()) {
        let origin = adw::PreferencesGroup::builder()
            .title(format!("Serveur Open Mailbox · {}", host(&server)))
            .description("Les comptes marqués « Serveur » viennent de ce serveur : les changer ici les change aussi dans la version web et sur vos autres appareils.")
            .build();
        let row = adw::ActionRow::builder().title("Connecté").subtitle(host(&server)).build();
        row.add_suffix(&crate::settings::button("Réglages du serveur…", None, "win.preferences-servers", &dialog));
        row.add_suffix(&crate::settings::button("Se déconnecter", Some("destructive-action"), "win.logout", &dialog));
        origin.add(&row);
        general.add(&origin);
    }
    let accounts = ui().accounts.borrow().clone();
    for account in accounts {
        let group = adw::PreferencesGroup::builder().title(&account.email).build();
        group.set_header_suffix(Some(&crate::settings::place_pill(&account.id)));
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
    pages.push(general);
    pages.push(crate::settings::servers_page(&dialog));

    if !crate::client().is_remote() && vault::OPEN.get().is_none() {
        let security = adw::PreferencesPage::builder().name("security").title("Sécurité").icon_name("channel-secure-symbolic").build();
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
        pages.push(security);
    }
    if vault::OPEN.get().is_some() {
        let security = adw::PreferencesPage::builder().name("security").title("Sécurité").icon_name("channel-secure-symbolic").build();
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
        pages.push(security);
    }
    pages.push(crate::settings::notifications_page());
    pages.push(crate::settings::reading_page());
    pages.push(crate::settings::blocked_page());
    pages.push(crate::settings::appearance_page());
    pages.push(crate::devices::page());
    pages.push(crate::settings::ai_page(&dialog));
    pages.push(crate::settings::about_page());
    crate::settings::assemble(&dialog, pages, show);
    dialog.present();
    dialog
}
