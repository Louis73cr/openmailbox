//! The compose window: new message, reply, reply all, forward.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};
use mail_ffi::{Account, Address, Draft, EmailSummary, OutgoingAttachment, RenderedBody};
use serde_json::json;

use crate::{client, reader, toast};

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    New,
    Reply,
    ReplyAll,
    Forward,
}

/// `Name <a@b>, c@d; …` → addresses.
/// "Annuler" stays this long after Send; the outbox holds the message a little longer.
const UNDO_SECONDS: u32 = 5;
const UNDO_HOLD_MS: i64 = UNDO_SECONDS as i64 * 1000 + 1500;

fn now_ms() -> i64 {
    glib::real_time() / 1000
}

/// 8:00 local, `days` from today.
fn at_eight(days: i32) -> i64 {
    let today = glib::DateTime::now_local().expect("local time");
    let day = today.add_days(days).expect("date");
    glib::DateTime::from_local(day.year(), day.month(), day.day_of_month(), 8, 0, 0.0).map(|d| d.to_unix() * 1000).unwrap_or_default()
}

/// Tomorrow or Monday at 8, or a day and time picked here.
fn schedule_popover(do_send: Rc<dyn Fn(Option<i64>)>) -> gtk::Popover {
    let popover = gtk::Popover::new();
    let column = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).margin_top(6).margin_bottom(6).margin_start(6).margin_end(6).build();
    let weekday = glib::DateTime::now_local().map(|d| d.day_of_week()).unwrap_or(1); // 1 = Monday
    let to_monday = 8 - weekday; // 1 to 7 days ahead
    for (label, days) in [("Demain à 8 h", 1), ("Lundi à 8 h", to_monday)] {
        let button = gtk::Button::builder().label(label).css_classes(["flat"]).build();
        let (do_send, popover) = (do_send.clone(), popover.clone());
        button.connect_clicked(move |_| {
            popover.popdown();
            do_send(Some(at_eight(days)));
        });
        column.append(&button);
    }
    column.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let calendar = gtk::Calendar::new();
    let hour = gtk::SpinButton::with_range(0.0, 23.0, 1.0);
    hour.set_value(8.0);
    let minute = gtk::SpinButton::with_range(0.0, 55.0, 5.0);
    let time = gtk::Box::builder().spacing(6).halign(gtk::Align::Center).build();
    time.append(&hour);
    time.append(&gtk::Label::new(Some("h")));
    time.append(&minute);
    let confirm = gtk::Button::builder().label("Programmer").css_classes(["suggested-action"]).build();
    {
        let (calendar, popover) = (calendar.clone(), popover.clone());
        confirm.connect_clicked(move |_| {
            let day = calendar.date();
            let at = glib::DateTime::from_local(day.year(), day.month(), day.day_of_month(), hour.value_as_int(), minute.value_as_int(), 0.0)
                .map(|d| d.to_unix() * 1000)
                .unwrap_or_default();
            if at <= now_ms() {
                toast("Choisissez un moment à venir");
                return;
            }
            popover.popdown();
            do_send(Some(at));
        });
    }
    column.append(&calendar);
    column.append(&time);
    column.append(&confirm);
    popover.set_child(Some(&column));
    popover
}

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
                body = format!("\n\nLe {when}, {} a écrit :\n{quoted}", reader::sender_with_address(email));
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
    let schedule = gtk::MenuButton::builder().icon_name("alarm-symbolic").tooltip_text("Programmer l'envoi").build();
    header.pack_end(&schedule);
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
    // After Send: a few seconds to take the message back, the composer still open.
    let pending = adw::Banner::builder().button_label("Annuler").build();
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.add_top_bar(&pending);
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
    // `None`: now, with UNDO_SECONDS to take it back; `Some(ms)`: at that time.
    let do_send: Rc<dyn Fn(Option<i64>)> = Rc::new({
        let (button, pending) = (send.clone(), pending.clone());
        move |send_at: Option<i64>| {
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
            let (button, toasts, window, pending, paths) = (button.clone(), toasts.clone(), window.clone(), pending.clone(), attachments.borrow().clone());
            glib::spawn_future_local(async move {
                // Through the server's uploads in both modes, so local and remote behave the same.
                let router = client();
                let backend = router.owner(&draft.account_id);
                let (account_id, at) = (draft.account_id.clone(), send_at.unwrap_or_else(|| now_ms() + UNDO_HOLD_MS));
                let result = gio::spawn_blocking(move || {
                    draft.attachments = paths
                        .iter()
                        .map(|path| {
                            let filename = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                            let (kind, _) = gio::content_type_guess(Some(&filename), None);
                            let mime_type = gio::content_type_get_mime_type(&kind).map(|m| m.to_string()).unwrap_or_else(|| "application/octet-stream".into());
                            router.upload(&account_id, path).map(|path| OutgoingAttachment { path, filename, mime_type })
                        })
                        .collect::<Result<Vec<_>, String>>()?;
                    router.call_on::<String>(backend, "sendLater", json!([draft, at]))
                })
                .await
                .unwrap_or_else(|_| Err("envoi interrompu".into()));
                let id = match result {
                    Ok(id) => id,
                    Err(error) => {
                        toasts.add_toast(adw::Toast::new(&format!("Envoi impossible : {error}")));
                        button.set_sensitive(true);
                        return;
                    }
                };
                if let Some(at) = send_at {
                    window.close();
                    toast(&format!("Envoi programmé : {}", reader::date(at as f64, true)));
                    glib::spawn_future_local(crate::refresh_sidebar());
                    return;
                }
                let left = Rc::new(std::cell::Cell::new(UNDO_SECONDS));
                pending.set_title(&format!("Envoi dans {UNDO_SECONDS} s…"));
                pending.set_revealed(true);
                let undone = Rc::new(std::cell::Cell::new(false));
                let handler = pending.connect_button_clicked({
                    let (undone, button, window) = (undone.clone(), button.clone(), window.clone());
                    move |banner| {
                        undone.set(true);
                        banner.set_revealed(false);
                        let (id, button, window) = (id.clone(), button.clone(), window.clone());
                        glib::spawn_future_local(async move {
                            let router = client();
                            let cancelled = gio::spawn_blocking(move || router.call_on::<bool>(backend, "cancelSend", json!([id]))).await;
                            if matches!(cancelled, Ok(Ok(true))) {
                                button.set_sensitive(true);
                            } else {
                                window.close();
                                toast("Trop tard : le message est parti");
                            }
                        });
                    }
                });
                let mut handler = Some(handler);
                glib::timeout_add_seconds_local(1, move || {
                    if undone.get() {
                        if let Some(handler) = handler.take() {
                            pending.disconnect(handler);
                        }
                        return glib::ControlFlow::Break;
                    }
                    left.set(left.get() - 1);
                    if left.get() == 0 {
                        window.close();
                        toast("Message envoyé");
                        return glib::ControlFlow::Break;
                    }
                    pending.set_title(&format!("Envoi dans {} s…", left.get()));
                    glib::ControlFlow::Continue
                });
            });
        }
    });
    send.connect_clicked({
        let do_send = do_send.clone();
        move |_| do_send(None)
    });
    schedule.set_popover(Some(&schedule_popover(do_send)));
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
