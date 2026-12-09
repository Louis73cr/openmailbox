//! The compose window: new message, reply, reply all, forward.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};
use mail_ffi::{Account, Address, Draft, EmailSummary, OutgoingAttachment, RenderedBody};
use serde_json::json;

use crate::{client, reader, rpc, toast};

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    New,
    Reply,
    ReplyAll,
    Forward,
}

/// `Name <a@b>, c@d; …` → addresses.
pub fn parse_addresses(text: &str) -> Vec<Address> {
    let mut parts = vec![String::new()];
    let mut quoted = false;
    for c in text.chars() {
        match c {
            '"' => quoted = !quoted,
            ',' | ';' if !quoted => parts.push(String::new()),
            _ => parts.last_mut().unwrap().push(c),
        }
    }
    parts
        .iter()
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
        .map(|part| match (part.rfind('<'), part.rfind('>')) {
            (Some(open), Some(close)) if open < close => {
                let name = part[..open].trim();
                Address { name: (!name.is_empty()).then(|| name.to_owned()), email: part[open + 1..close].trim().to_owned() }
            }
            _ => Address { name: None, email: part.to_owned() },
        })
        .collect()
}

fn format_addresses(list: &[Address]) -> String {
    list.iter()
        .map(|a| match &a.name {
            Some(name) if name.contains([',', ';']) => format!("\"{name}\" <{}>", a.email),
            Some(name) if !name.is_empty() => format!("{name} <{}>", a.email),
            _ => a.email.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn prefixed(prefix: &str, subject: &str) -> String {
    if subject.to_lowercase().starts_with(&prefix.to_lowercase()) { subject.to_owned() } else { format!("{prefix} {subject}") }
}

fn entry(placeholder: &str, text: &str) -> gtk::Entry {
    gtk::Entry::builder().placeholder_text(placeholder).text(text).hexpand(true).build()
}

pub fn open(parent: &impl IsA<gtk::Window>, accounts: &[Account], kind: Kind, source: Option<(EmailSummary, Option<RenderedBody>)>, to: &str) {
    if accounts.is_empty() {
        toast("Ajoutez d'abord un compte mail");
        return;
    }
    let own: Vec<String> = accounts.iter().map(|a| a.email.to_lowercase()).collect();
    let (mut to_list, mut cc_list, mut subject, mut body, mut account_index) = (parse_addresses(to), vec![], String::new(), String::new(), 0);
    let mut reply_to = None;
    if let Some((email, rendered)) = &source {
        account_index = accounts.iter().position(|a| a.id == email.account_id).unwrap_or(0);
        let original = email.subject.clone().unwrap_or_default();
        let text = rendered.as_ref().map(|b| b.text.clone()).unwrap_or_default();
        let when = reader::date(email.received_at, true);
        match kind {
            Kind::Reply | Kind::ReplyAll => {
                to_list = email.from.clone();
                if kind == Kind::ReplyAll {
                    to_list.extend(email.to.iter().cloned());
                    cc_list = email.cc.clone();
                }
                let mine = |a: &Address| own.contains(&a.email.to_lowercase());
                to_list.retain(|a| !mine(a));
                cc_list.retain(|a| !mine(a));
                if to_list.is_empty() {
                    to_list = email.from.clone();
                }
                subject = prefixed("Re:", &original);
                let quoted: String = text.lines().map(|line| format!("> {line}\n")).collect();
                body = format!("\n\nLe {when}, {} a écrit :\n{quoted}", reader::sender(email));
                reply_to = Some(email.id.clone());
            }
            Kind::Forward => {
                subject = prefixed("Fwd:", &original);
                body = format!(
                    "\n\n---------- Message transféré ----------\nDe : {}\nDate : {when}\nObjet : {original}\nÀ : {}\n\n{text}",
                    format_addresses(&email.from),
                    format_addresses(&email.to)
                );
            }
            Kind::New => {}
        }
    }

    let window = adw::Window::builder()
        .transient_for(parent)
        .default_width(760)
        .default_height(680)
        .title(match kind {
            Kind::New => "Nouveau message",
            Kind::Reply | Kind::ReplyAll => "Répondre",
            Kind::Forward => "Transférer",
        })
        .build();
    let toasts = adw::ToastOverlay::new();
    let header = adw::HeaderBar::new();
    let send = gtk::Button::builder().label("Envoyer").tooltip_text("Envoyer (Ctrl+Entrée)").css_classes(["suggested-action"]).build();
    let attach = gtk::Button::builder().icon_name("mail-attachment-symbolic").tooltip_text("Joindre un fichier").build();
    header.pack_end(&send);
    header.pack_start(&attach);

    let labels: Vec<String> = accounts.iter().map(|a| format!("{} <{}>", a.display_name, a.email)).collect();
    let from = gtk::DropDown::from_strings(&labels.iter().map(String::as_str).collect::<Vec<_>>());
    from.set_selected(account_index as u32);
    from.set_hexpand(true);
    let to_entry = entry("Destinataires", &format_addresses(&to_list));
    let cc_entry = entry("Cc", &format_addresses(&cc_list));
    let bcc_entry = entry("Cci", "");
    let subject_entry = entry("Objet", &subject);
    let grid = gtk::Grid::builder().row_spacing(8).column_spacing(12).margin_top(12).margin_start(16).margin_end(16).build();
    for (row, (label, widget)) in [
        ("De", from.upcast_ref::<gtk::Widget>()),
        ("À", to_entry.upcast_ref()),
        ("Cc", cc_entry.upcast_ref()),
        ("Cci", bcc_entry.upcast_ref()),
        ("Objet", subject_entry.upcast_ref()),
    ]
    .into_iter()
    .enumerate()
    {
        grid.attach(&gtk::Label::builder().label(label).xalign(1.0).css_classes(["dim-label"]).build(), 0, row as i32, 1, 1);
        grid.attach(widget, 1, row as i32, 1, 1);
    }
    let files = gtk::FlowBox::builder().selection_mode(gtk::SelectionMode::None).margin_start(16).margin_end(16).build();
    let text = gtk::TextView::builder().wrap_mode(gtk::WrapMode::WordChar).left_margin(16).right_margin(16).top_margin(12).bottom_margin(12).build();
    text.buffer().set_text(&body);
    text.buffer().place_cursor(&text.buffer().start_iter());
    let scroller = gtk::ScrolledWindow::builder().child(&text).vexpand(true).build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.append(&grid);
    content.append(&files);
    content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    content.append(&scroller);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(&content));
    toasts.set_child(Some(&view));
    window.set_content(Some(&toasts));

    let attachments: Rc<RefCell<Vec<PathBuf>>> = Rc::default();
    {
        let (window, attachments, files) = (window.clone(), attachments.clone(), files.clone());
        attach.connect_clicked(move |_| {
            let (window, attachments, files) = (window.clone(), attachments.clone(), files.clone());
            glib::spawn_future_local(async move {
                let Ok(picked) = gtk::FileDialog::new().open_multiple_future(Some(&window)).await else { return };
                for file in picked.iter::<gio::File>().flatten() {
                    let Some(path) = file.path() else { continue };
                    let chip = gtk::Box::new(gtk::Orientation::Horizontal, 4);
                    chip.append(&gtk::Label::new(Some(&path.file_name().unwrap_or_default().to_string_lossy())));
                    let remove = gtk::Button::builder().icon_name("window-close-symbolic").css_classes(["flat", "circular"]).build();
                    chip.append(&remove);
                    files.insert(&chip, -1);
                    attachments.borrow_mut().push(path.clone());
                    let (attachments, files) = (attachments.clone(), files.clone());
                    remove.connect_clicked(move |button| {
                        attachments.borrow_mut().retain(|p| p != &path);
                        if let Some(child) = button.parent().and_then(|chip| chip.parent()) {
                            files.remove(&child);
                        }
                    });
                }
            });
        });
    }

    let accounts = accounts.to_vec();
    let focus = if to_list.is_empty() { to_entry.clone().upcast::<gtk::Widget>() } else { text.clone().upcast() };
    let compose_window = window.clone();
    let send_button = send.clone();
    send.connect_clicked(move |button| {
        let buffer = text.buffer();
        let body_text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false).to_string();
        let account = &accounts[(from.selected() as usize).min(accounts.len() - 1)];
        let mut draft = Draft {
            account_id: account.id.clone(),
            to: parse_addresses(&to_entry.text()),
            cc: parse_addresses(&cc_entry.text()),
            bcc: parse_addresses(&bcc_entry.text()),
            subject: subject_entry.text().to_string(),
            body_text,
            body_html: None,
            in_reply_to_email_id: reply_to.clone(),
            attachments: vec![],
            from: None,
        };
        if draft.to.is_empty() && draft.cc.is_empty() && draft.bcc.is_empty() {
            toasts.add_toast(adw::Toast::new("Ajoutez un destinataire"));
            return;
        }
        button.set_sensitive(false);
        let (button, toasts, window, paths) = (button.clone(), toasts.clone(), window.clone(), attachments.borrow().clone());
        glib::spawn_future_local(async move {
            // Through the server's uploads in both modes, so local and remote behave the same.
            let client = client();
            let uploaded = gio::spawn_blocking(move || {
                paths
                    .iter()
                    .map(|path| {
                        let filename = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                        let (kind, _) = gio::content_type_guess(Some(&filename), None);
                        let mime_type = gio::content_type_get_mime_type(&kind).map(|m| m.to_string()).unwrap_or_else(|| "application/octet-stream".into());
                        client.upload(path).map(|path| OutgoingAttachment { path, filename, mime_type })
                    })
                    .collect::<Result<Vec<_>, String>>()
            })
            .await
            .unwrap_or_else(|_| Err("envoi interrompu".into()));
            let result = match uploaded {
                Ok(files) => {
                    draft.attachments = files;
                    rpc::<()>("send", json!([draft])).await
                }
                Err(error) => Err(error),
            };
            match result {
                Ok(()) => {
                    window.close();
                    toast("Message envoyé");
                }
                Err(error) => {
                    toasts.add_toast(adw::Toast::new(&format!("Envoi impossible : {error}")));
                    button.set_sensitive(true);
                }
            }
        });
    });
    // Ctrl+Entrée or Ctrl+Maj+D sends, from any field.
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let sender = send_button.clone();
    keys.connect_key_pressed(move |_, key, _, state| {
        let control = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
        let shift = state.contains(gtk::gdk::ModifierType::SHIFT_MASK);
        if control && (matches!(key, gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter) || (shift && matches!(key, gtk::gdk::Key::d | gtk::gdk::Key::D))) {
            if sender.is_sensitive() {
                sender.emit_clicked();
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    compose_window.add_controller(keys);
    compose_window.present();
    focus.grab_focus();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_recipients() {
        let list = parse_addresses(r#""Croci, Louis" <louis@test.fr>; eve@test.fr, , Bob <bob@x.io>"#);
        let emails: Vec<_> = list.iter().map(|a| a.email.as_str()).collect();
        assert_eq!(emails, ["louis@test.fr", "eve@test.fr", "bob@x.io"]);
        assert_eq!(list[0].name.as_deref(), Some("Croci, Louis"));
        assert_eq!(list[1].name, None);
        assert_eq!(prefixed("Re:", "RE: hello"), "RE: hello");
        assert_eq!(prefixed("Re:", "hello"), "Re: hello");
    }
}
