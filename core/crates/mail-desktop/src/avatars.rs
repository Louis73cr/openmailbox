//! Sender logos, as the web finds them (src/features/avatars): Gravatar, then for company
//! domains BIMI, apple-touch-icon and favicon, all fetched through the server's image proxy.

use std::cell::RefCell;
use std::collections::HashMap;

use gtk::{gdk, gio, glib};
use sha2::{Digest, Sha256};

const PERSONAL: &[&str] = &[
    "gmail.com", "googlemail.com", "icloud.com", "me.com", "mac.com", "outlook.com", "outlook.fr", "hotmail.com",
    "hotmail.fr", "live.com", "live.fr", "msn.com", "yahoo.com", "yahoo.fr", "ymail.com", "aol.fr", "bbox.fr",
    "club-internet.fr", "fastmail.com", "free.fr", "hey.com", "laposte.net", "mail.com", "mail.ru", "neuf.fr",
    "numericable.fr", "orange.fr", "pm.me", "proton.me", "protonmail.com", "sfr.fr", "tuta.io", "tutanota.com",
    "wanadoo.fr", "web.de", "yandex.com", "yandex.ru", "zohomail.com",
];
const PERSONAL_BRANDS: &[&str] = &["aol", "gmail", "gmx", "hotmail", "icloud", "live", "msn", "outlook", "yahoo"];
const SECOND_LEVELS: &[&str] = &["ac", "co", "com", "edu", "gouv", "gov", "ne", "net", "or", "org"];

thread_local! {
    // ponytail: memory only, looked up again at each launch; a disk cache if that gets slow.
    static FOUND: RefCell<HashMap<String, Option<gdk::Texture>>> = RefCell::default();
    static PENDING: RefCell<HashMap<String, Vec<adw::Avatar>>> = RefCell::default();
}

fn organization(domain: &str) -> String {
    let labels: Vec<&str> = domain.split('.').collect();
    let n = labels.len();
    let keep = if n > 2 && labels[n - 1].len() == 2 && SECOND_LEVELS.contains(&labels[n - 2]) { 3 } else { 2 };
    labels[n.saturating_sub(keep)..].join(".")
}

fn sources(address: &str) -> Vec<String> {
    let Some((_, domain)) = address.split_once('@').filter(|(_, d)| d.contains('.')) else { return vec![] };
    let hash: String = Sha256::digest(address.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    let mut sources = vec![format!("https://gravatar.com/avatar/{hash}?s=128&d=404")];
    let org = organization(domain);
    if !PERSONAL.contains(&org.as_str()) && !PERSONAL_BRANDS.contains(&org.split('.').next().unwrap_or("")) {
        if let Some(logo) = bimi(domain).or_else(|| (org != domain).then(|| bimi(&org)).flatten()) {
            sources.push(logo);
        }
        sources.push(format!("https://{org}/apple-touch-icon.png"));
        sources.push(format!("https://{org}/favicon.ico"));
    }
    sources
}

/// The logo a domain publishes in its BIMI record (`default._bimi`), over DNS-over-HTTPS.
fn bimi(domain: &str) -> Option<String> {
    let url = format!("https://cloudflare-dns.com/dns-query?name=default._bimi.{domain}&type=TXT");
    let mut response = ureq::get(&url).header("accept", "application/dns-json").call().ok()?;
    let body: serde_json::Value = response.body_mut().read_json().ok()?;
    body["Answer"].as_array()?.iter().filter(|a| a["type"] == 16).find_map(|answer| {
        let text: String = answer["data"].as_str()?.split('"').skip(1).step_by(2).collect();
        let tags: HashMap<String, String> = text
            .split(';')
            .filter_map(|tag| tag.trim().split_once('='))
            .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_owned()))
            .collect();
        let location = tags.get("l")?;
        (tags.get("v")?.eq_ignore_ascii_case("BIMI1") && location.starts_with("https://")).then(|| location.clone())
    })
}

fn look_up(address: &str) -> Option<Vec<u8>> {
    let client = crate::client();
    sources(address).iter().find_map(|source| client.image(source))
}

/// Puts the sender's logo on `avatar` once found (initials meanwhile, and when there is none).
pub fn attach(avatar: &adw::Avatar, address: &str) {
    if !crate::settings::prefs().contact_pictures {
        return;
    }
    let address = address.trim().to_lowercase();
    if let Some(found) = FOUND.with(|found| found.borrow().get(&address).cloned()) {
        avatar.set_custom_image(found.as_ref());
        return;
    }
    let first = PENDING.with(|pending| {
        let mut pending = pending.borrow_mut();
        let waiting = pending.entry(address.clone()).or_default();
        waiting.push(avatar.clone());
        waiting.len() == 1
    });
    if !first {
        return;
    }
    glib::spawn_future_local(async move {
        let key = address.clone();
        let bytes = gio::spawn_blocking(move || look_up(&key)).await.ok().flatten();
        let texture = bytes.and_then(|bytes| gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes)).ok());
        FOUND.with(|found| found.borrow_mut().insert(address.clone(), texture.clone()));
        for avatar in PENDING.with(|pending| pending.borrow_mut().remove(&address)).unwrap_or_default() {
            avatar.set_custom_image(texture.as_ref());
        }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn organization_keeps_second_level_suffixes() {
        assert_eq!(super::organization("mail.ovh.net"), "ovh.net");
        assert_eq!(super::organization("news.bbc.co.uk"), "bbc.co.uk");
        assert_eq!(super::organization("ahrefs.com"), "ahrefs.com");
    }
}
