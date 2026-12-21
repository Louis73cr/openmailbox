//! The reading pane: one WebKit page per thread, each message body in a sandboxed iframe with the
//! phone's CSP (src/features/reader/readerPage.ts) and its dark-mode recoloring (HtmlBody.web.tsx).

use std::collections::HashSet;

use gtk::glib;
use mail_ffi::{EmailSummary, RenderedBody, UnsubscribeStatus};
use webkit::prelude::*;

pub struct Colors {
    background: &'static str,
    text: &'static str,
    quote: &'static str,
    rule: &'static str,
    link: &'static str,
}

const LIGHT: Colors = Colors { background: "#ffffff", text: "#1a1a1a", quote: "#555555", rule: "#d0d0d0", link: "#0b6bcb" };
const DARK: Colors = Colors { background: "#1c1c1e", text: "#f1f1f1", quote: "#aaaaaa", rule: "#48484a", link: "#4ea5ff" };

const FONT: &str = "system-ui, Cantarell, 'Helvetica Neue', sans-serif";

pub fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(c),
        }
    }
    escaped
}

fn document_for(html: &str, allow_remote: bool, page: &Colors) -> String {
    let images = if allow_remote { "data: https: http:" } else { "data:" };
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; img-src {images}; font-src data:; media-src 'none'; frame-src 'none'; form-action 'none';">
<style>
html, body {{ margin: 0; padding: 0; background: {bg}; color: {text}; }}
/* Beats a mail's own `html, body {{ height: 100% !important }}`, which comes later. */
:root:root, :root:root > body {{ height: auto !important; min-height: 0 !important; }}
a {{ color: {link}; }}
body {{ padding: 4px 2px; font: 15px/1.45 {FONT}; overflow-wrap: break-word; }}
img {{ max-width: 100%; height: auto; }}
pre {{ white-space: pre-wrap; }}
blockquote {{ margin: 0 0 0 8px; padding-left: 10px; border-left: 3px solid {rule}; color: {quote}; }}
</style></head><body>{html}</body></html>"#,
        bg = page.background,
        text = page.text,
        link = page.link,
        rule = page.rule,
        quote = page.quote,
    )
}

pub fn sender(email: &EmailSummary) -> String {
    email.from.first().map(|address| address.name.clone().filter(|name| !name.is_empty()).unwrap_or_else(|| address.email.clone())).unwrap_or_default()
}

/// The sender as "Name <address>", or the bare address when there is no name.
pub fn sender_with_address(email: &EmailSummary) -> String {
    email.from.first().map(labelled).unwrap_or_default()
}

fn labelled(address: &mail_ffi::Address) -> String {
    match address.name.as_deref().filter(|name| !name.is_empty() && *name != address.email) {
        Some(name) => format!("{name} <{}>", address.email),
        None => address.email.clone(),
    }
}

pub fn date(milliseconds: f64, long: bool) -> String {
    let Ok(date) = glib::DateTime::from_unix_local((milliseconds / 1000.0) as i64) else { return String::new() };
    let today = glib::DateTime::now_local().ok();
    let format = if long {
        "%e %B %Y, %H:%M"
    } else if today.as_ref().is_some_and(|today| today.ymd() == date.ymd()) {
        "%H:%M"
    } else if today.is_some_and(|today| today.year() == date.year()) {
        "%e %b"
    } else {
        "%d/%m/%Y"
    };
    date.format(format).map(|text| text.trim().to_string()).unwrap_or_default()
}

fn size(bytes: f64) -> String {
    match bytes {
        b if b >= 1e6 => format!("{:.1} Mo", b / 1e6),
        b if b >= 1e3 => format!("{:.0} ko", b / 1e3),
        b => format!("{b:.0} o"),
    }
}

fn addresses(list: &[mail_ffi::Address]) -> String {
    list.iter().map(labelled).collect::<Vec<_>>().join(", ")
}

/// The whole thread; `omb://` links are handled by the app (see `webview`).
pub fn page(
    subject: &str,
    messages: &[(EmailSummary, Option<RenderedBody>)],
    remote_allowed: &HashSet<String>,
    unsubscribed: &std::collections::HashMap<String, UnsubscribeStatus>,
    dark: bool,
) -> String {
    let colors = if dark { &DARK } else { &LIGHT };
    let mut articles = String::new();
    let last = messages.len().saturating_sub(1);
    for (position, (email, body)) in messages.iter().enumerate() {
        let from = email.from.first();
        let initial = sender(email).chars().next().unwrap_or('?').to_uppercase().to_string();
        let hue = from.map(|a| a.email.bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b.into())) % 360).unwrap_or(0);
        let mut recipients = format!("À : {}", escape(&addresses(&email.to)));
        if !email.cc.is_empty() {
            recipients.push_str(&format!(" · Cc : {}", escape(&addresses(&email.cc))));
        }
        // Like the phone: the unread messages and the last one open, the others folded to a line.
        let open = position == last || !email.is_seen;
        articles.push_str(&format!(
            r#"<details{open}><summary><div class="avatar" style="background:hsl({hue} 55% 45%)">{initial}</div><div class="who"><strong>{name}</strong> <span class="addr">{address}</span><div class="to">{recipients}</div><div class="preview">{preview}</div></div><time>{date}</time></summary>"#,
            open = if open { " open" } else { "" },
            initial = escape(&initial),
            name = escape(&sender(email)),
            address = from.map(|a| format!("&lt;{}&gt;", escape(&a.email))).unwrap_or_default(),
            preview = escape(email.preview.as_deref().unwrap_or("")),
            date = escape(&date(email.received_at, true)),
        ));
        match body {
            Some(body) => {
                let id = escape(&email.id);
                match unsubscribed.get(&email.id) {
                    Some(status) if status.ignored => articles.push_str(&format!(
                        r#"<div class="banner warning">Vous vous êtes désabonné de cette newsletter le {}, mais l'expéditeur n'a pas respecté votre choix : ses mails vont dans Indésirable. <a href="omb://keep-sender/{id}"><b>Annuler</b></a></div>"#,
                        escape(&date(status.since, false))
                    )),
                    Some(_) => articles.push_str(&format!(
                        r#"<div class="banner">Désabonné de cette liste : ses prochains mails iront dans Indésirable. <a href="omb://keep-sender/{id}"><b>Annuler</b></a></div>"#
                    )),
                    None if body.unsubscribe.is_some() => articles.push_str(&format!(
                        r#"<a class="banner" href="omb://unsubscribe/{id}">Ce message vient d'une liste de diffusion · <b>Se désabonner</b></a>"#
                    )),
                    None => {}
                }
                let address = from.map(|a| a.email.as_str()).unwrap_or("");
                let allowed = crate::settings::images_trusted(address) || remote_allowed.contains(&email.id);
                if body.html.is_some() && body.has_remote_content && !allowed {
                    let id = escape(&email.id);
                    let mut always = String::new();
                    if let Some((_, domain)) = address.rsplit_once('@') {
                        always = format!(
                            r#" · Toujours pour <a href="omb://trust-sender/{id}"><b>{}</b></a> · <a href="omb://trust-domain/{id}"><b>tout {}</b></a>"#,
                            escape(address),
                            escape(domain)
                        );
                    }
                    articles.push_str(&format!(r#"<div class="banner">Images distantes bloquées · <a href="omb://remote/{id}"><b>Afficher</b></a>{always}</div>"#));
                }
                let content = match &body.html {
                    Some(html) => html.clone(),
                    None => format!(r#"<div style="white-space:pre-wrap">{}</div>"#, escape(&body.text)),
                };
                articles.push_str(&format!(
                    r#"<iframe sandbox="allow-same-origin" srcdoc="{}"></iframe>"#,
                    escape(&document_for(&content, allowed, colors))
                ));
                if !body.attachments.is_empty() {
                    articles.push_str(r#"<div class="files">"#);
                    for file in &body.attachments {
                        articles.push_str(&format!(
                            r#"<a href="omb://attachment/{}/{}">📎 {} <span>{}</span></a>"#,
                            escape(&email.id),
                            file.index,
                            escape(&file.filename),
                            size(file.size)
                        ));
                    }
                    articles.push_str("</div>");
                }
            }
            None => articles.push_str(r#"<p class="error">Impossible de charger ce message.</p>"#),
        }
        articles.push_str("</details>");
    }
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><style>
:root {{ color-scheme: {scheme}; }}
html, body {{ margin: 0; background: transparent; color: {text}; font: 14px/1.4 {FONT}; }}
body {{ padding: 16px 20px 40px; }}
h1 {{ font-size: 22px; font-weight: 700; margin: 4px 4px 16px; }}
details {{ background: {bg}; border-radius: 12px; padding: 14px 16px; margin-bottom: 12px; box-shadow: 0 1px 3px rgb(0 0 0 / 0.12); }}
summary {{ display: flex; gap: 12px; align-items: flex-start; cursor: pointer; list-style: none; }}
summary::-webkit-details-marker {{ display: none; }}
details[open] > summary {{ margin-bottom: 10px; }}
details:not([open]) .to, details[open] .preview {{ display: none; }}
.preview {{ color: {quote}; margin-top: 2px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }}
.avatar {{ flex: none; width: 36px; height: 36px; border-radius: 50%; color: #fff; display: grid; place-items: center; font-weight: 700; }}
.who {{ flex: 1; min-width: 0; }}
.addr, .to, time {{ color: {quote}; font-size: 12.5px; }}
.to {{ margin-top: 2px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }}
time {{ flex: none; }}
iframe {{ display: block; width: 100%; height: 60px; border: 0; }}
.banner {{ display: block; padding: 8px 12px; margin: 4px 0 10px; border-radius: 8px; background: {rule}55; color: {text}; text-decoration: none; font-size: 13px; }}
.banner b {{ color: {link}; }}
.banner a {{ text-decoration: none; }}
.banner.warning {{ background: #ff950026; border-left: 3px solid #ff9500; }}
.files {{ display: flex; flex-wrap: wrap; gap: 8px; margin-top: 12px; }}
.files a {{ padding: 6px 10px; border-radius: 8px; border: 1px solid {rule}; color: {text}; text-decoration: none; font-size: 13px; }}
.files span {{ color: {quote}; }}
.error {{ color: #d33; }}
</style></head><body><h1>{subject}</h1>{articles}<script>
const DARK = {dark};
{ADAPT_COLOR}
function darken(document) {{
  const view = document.defaultView;
  if (!view) return;
  const changes = [];
  document.querySelectorAll('body, body *').forEach((element) => {{
    const style = view.getComputedStyle(element);
    changes.push([element, 'color', adaptColor(style.color, false)]);
    changes.push([element, 'background-color', adaptColor(style.backgroundColor, true)]);
    for (const side of ['top', 'right', 'bottom', 'left']) {{
      if (parseFloat(style.getPropertyValue('border-' + side + '-width'))) {{
        changes.push([element, 'border-' + side + '-color', adaptColor(style.getPropertyValue('border-' + side + '-color'), true)]);
      }}
    }}
  }});
  for (const [element, property, value] of changes) if (value) element.style.setProperty(property, value, 'important');
}}
for (const frame of document.querySelectorAll('iframe')) {{
  // Once per document: the frame starts on an empty about:blank before its srcdoc.
  const setup = () => {{
    const d = frame.contentDocument;
    if (!d || !d.body || d.ombReady || d.location.href !== 'about:srcdoc') return;
    d.ombReady = true;
    if (DARK) darken(d);
    const measure = () => {{ frame.style.height = Math.max(40, Math.ceil(d.documentElement.getBoundingClientRect().height)) + 'px'; }};
    measure();
    // A folded message is laid out only once unfolded.
    const details = frame.closest('details');
    if (details) details.addEventListener('toggle', () => {{ if (details.open) measure(); }});
    new ResizeObserver(measure).observe(d.documentElement);
    d.addEventListener('click', (event) => {{
      const link = event.target.closest ? event.target.closest('a[href]') : null;
      if (!link) return;
      event.preventDefault();
      if (/^(https?|mailto):/i.test(link.href)) location.href = link.href;
    }});
  }};
  frame.addEventListener('load', setup);
  if (frame.contentDocument && frame.contentDocument.readyState === 'complete') setup();
}}
</script></body></html>"#,
        scheme = if dark { "dark" } else { "light" },
        text = colors.text,
        bg = colors.background,
        quote = colors.quote,
        rule = colors.rule,
        link = colors.link,
        subject = escape(subject),
    )
}

const ADAPT_COLOR: &str = r#"
function adaptColor(color, background) {
  if (color.indexOf('rgb') !== 0) return null;
  var channels = color.match(/[\d.]+/g);
  var alpha = channels.length > 3 ? Number(channels[3]) : 1;
  if (alpha === 0) return null;
  var r = channels[0] / 255, g = channels[1] / 255, b = channels[2] / 255;
  var luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
  if (background !== (luma > 0.5)) return null;
  var max = Math.max(r, g, b), min = Math.min(r, g, b), delta = max - min, sum = max + min;
  var hue = 0, saturation = 0;
  if (delta) {
    saturation = delta / (sum > 1 ? 2 - sum : sum);
    hue = max === r ? (g - b) / delta + (g < b ? 6 : 0) : max === g ? (b - r) / delta + 2 : (r - g) / delta + 4;
  }
  var lightness = background ? 0.11 + (1 - luma) * 0.48 : 0.95 - luma * 0.7;
  return 'hsla(' + Math.round(hue * 60) + ', ' + Math.round(saturation * 100) + '%, ' + Math.round(lightness * 100) + '%, ' + alpha + ')';
}
"#;

/// Our page and its srcdoc frames load; every other navigation goes to `on_link` instead.
pub fn webview(on_link: impl Fn(String) + 'static) -> webkit::WebView {
    let view = webkit::WebView::new();
    if let Some(settings) = WebViewExt::settings(&view) {
        settings.set_javascript_can_open_windows_automatically(false);
        settings.set_enable_developer_extras(false);
        settings.set_enable_html5_local_storage(false);
        settings.set_enable_html5_database(false);
    }
    view.set_background_color(&gtk::gdk::RGBA::new(0.0, 0.0, 0.0, 0.0));
    view.connect_decide_policy(move |_, decision, kind| {
        if !matches!(kind, webkit::PolicyDecisionType::NavigationAction | webkit::PolicyDecisionType::NewWindowAction) {
            return false;
        }
        let uri = decision
            .downcast_ref::<webkit::NavigationPolicyDecision>()
            .and_then(|decision| decision.navigation_action())
            .and_then(|action| action.request())
            .and_then(|request| request.uri())
            .map(|uri| uri.to_string())
            .unwrap_or_default();
        if uri.starts_with("about:") {
            return false;
        }
        decision.ignore();
        on_link(uri);
        true
    });
    view
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mail_html_cannot_escape_its_frame() {
        let email = EmailSummary {
            id: "1".into(),
            account_id: "a".into(),
            thread_id: "t".into(),
            subject: Some("<b>Hi</b>".into()),
            from: vec![mail_ffi::Address { name: Some("Eve \"<x>\"".into()), email: "eve@test".into() }],
            to: vec![],
            cc: vec![],
            preview: None,
            received_at: 0.0,
            is_seen: true,
            is_flagged: false,
            is_answered: false,
            has_attachment: false,
        };
        let body = RenderedBody {
            html: Some(r#""></iframe><script>alert(1)</script>"#.into()),
            text: String::new(),
            has_remote_content: true,
            attachments: vec![],
            unsubscribe: None,
        };
        let html = page("<b>Hi</b>", &[(email.clone(), Some(body.clone()))], &HashSet::new(), &Default::default(), false);
        assert!(!html.contains("<script>alert"));
        assert!(!html.contains("<b>Hi</b>"));
        assert!(html.contains("omb://remote/1"));
        assert!(html.contains("img-src data:;"));
        // A sender writing again after the unsubscribe: the warning, with a way back.
        let ignored = [("1".to_owned(), super::UnsubscribeStatus { since: 0.0, ignored: true })].into_iter().collect();
        let html = page("s", &[(email.clone(), Some(body))], &HashSet::new(), &ignored, false);
        assert!(html.contains("pas respecté votre choix") && html.contains("omb://keep-sender/1"));
        // Read messages before the last fold, like on the phone; the last stays open.
        let html = page("s", &[(email.clone(), None), (email, None)], &HashSet::new(), &Default::default(), false);
        assert_eq!(html.matches("<details open>").count(), 1);
        assert_eq!(html.matches("<details>").count(), 1);
    }
}
