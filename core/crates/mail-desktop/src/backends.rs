//! Where each account lives when signed in to a server: on the server, or on this computer.
//! The window talks to one `Router`; each call goes to the backend owning its account, folder
//! or message, and calls over every account (lists, unified inbox, search) ask both and merge.
//! Without a server there is a single backend and every call goes straight to it.

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use mail_ffi::CoreEvent;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::api::Client;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Backend {
    /// The server when signed in to one, else this computer.
    Primary,
    /// This computer, next to a server.
    Local,
}

pub struct Router {
    pub primary: Arc<Client>,
    local: OnceLock<Arc<Client>>,
    events: Mutex<Option<async_channel::Sender<CoreEvent>>>,
}

/// Both backends number their accounts, folders and messages from 1: the local ones carry this
/// prefix in the window, so an id always says where it lives.
const LOCAL: &str = "local:";

fn is_id_key(key: &str) -> bool {
    key == "id" || key.ends_with("Id") || key.ends_with("Ids")
}

/// `change` on every id in `value`: the strings under id keys, and the positional arguments.
fn each_id(value: &mut Value, change: &impl Fn(&mut String)) {
    fn ids(value: &mut Value, change: &impl Fn(&mut String)) {
        match value {
            Value::String(text) => change(text),
            Value::Array(items) => items.iter_mut().for_each(|item| ids(item, change)),
            _ => {}
        }
    }
    fn walk(value: &mut Value, change: &impl Fn(&mut String)) {
        match value {
            Value::Object(map) => {
                for (key, value) in map.iter_mut() {
                    if is_id_key(key) { ids(value, change) } else { walk(value, change) }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| walk(item, change)),
            _ => {}
        }
    }
    walk(value, change);
}

fn to_local(mut args: Value) -> Value {
    let strip = |text: &mut String| {
        if let Some(rest) = text.strip_prefix(LOCAL) {
            *text = rest.to_owned();
        }
    };
    if let Value::Array(items) = &mut args {
        for item in items.iter_mut() {
            if let Value::String(text) = item { strip(text) }
        }
    }
    each_id(&mut args, &strip);
    args
}

fn from_local(mut result: Value) -> Value {
    each_id(&mut result, &|text: &mut String| {
        if !text.is_empty() {
            text.insert_str(0, LOCAL)
        }
    });
    result
}

/// The first `key` anywhere in `value`.
fn find<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => map.get(key).or_else(|| map.values().find_map(|v| find(v, key))),
        Value::Array(items) => items.iter().find_map(|v| find(v, key)),
        _ => None,
    }
}

/// The unified list's position in each backend.
#[derive(serde::Serialize, serde::Deserialize, Default, Debug, PartialEq)]
#[serde(default)]
struct Cursors {
    primary: Option<String>,
    local: Option<String>,
    primary_done: bool,
    local_done: bool,
}

impl Router {
    pub fn new(primary: Client) -> Router {
        Router { primary: Arc::new(primary), local: OnceLock::new(), events: Mutex::default() }
    }

    pub fn is_remote(&self) -> bool {
        self.primary.is_remote()
    }

    pub fn has_local(&self) -> bool {
        self.local.get().is_some()
    }

    /// Adds this computer's mail next to the server's (once).
    pub fn set_local(&self, client: Client) {
        let client = Arc::new(client);
        if self.local.set(client.clone()).is_ok()
            && let Some(sender) = self.events.lock().unwrap().clone()
        {
            client.events(sender);
        }
    }

    pub fn client(&self, backend: Backend) -> Arc<Client> {
        match (backend, self.local.get()) {
            (Backend::Local, Some(local)) => local.clone(),
            _ => self.primary.clone(),
        }
    }

    pub fn owner(&self, id: &str) -> Backend {
        if self.has_local() && id.starts_with(LOCAL) { Backend::Local } else { Backend::Primary }
    }

    fn backends(&self) -> Vec<Backend> {
        if self.has_local() { vec![Backend::Primary, Backend::Local] } else { vec![Backend::Primary] }
    }

    /// On one backend, the local one's ids marked as such.
    pub fn call_on<T: DeserializeOwned>(&self, backend: Backend, method: &str, args: Value) -> Result<T, String> {
        let result: Value = match backend {
            Backend::Local => from_local(self.client(backend).call(method, to_local(args))?),
            Backend::Primary => self.client(backend).call(method, args)?,
        };
        serde_json::from_value(result).map_err(|e| e.to_string())
    }

    /// The same call on every backend, the lists put together (first error wins).
    fn everywhere(&self, method: &str, args: &Value) -> Result<Value, String> {
        let mut merged = vec![];
        for backend in self.backends() {
            match self.call_on::<Value>(backend, method, args.clone())? {
                Value::Array(items) => merged.extend(items),
                Value::Null => {}
                other => return Ok(other),
            }
        }
        Ok(Value::Array(merged))
    }

    pub fn call<T: DeserializeOwned>(&self, method: &str, args: Value) -> Result<T, String> {
        if !self.has_local() {
            return self.primary.call(method, args);
        }
        let first = args.get(0).cloned().unwrap_or(Value::Null);
        let result = match method {
            "listAccounts" | "checkNewMail" | "onForeground" | "scheduledSends" | "blockedSenders" => self.everywhere(method, &args)?,
            "listMailboxes" | "syncNow" if first.is_null() => self.everywhere(method, &args)?,
            "search" => self.search(&args)?,
            "listThreads" => match find(&first, "mailboxId").and_then(Value::as_str) {
                Some(mailbox) => self.call_on(self.owner(mailbox), method, args)?,
                None => self.unified_threads(args)?,
            },
            "threadEmails" => {
                let backend = self.owner(args[1].as_str().unwrap_or_default());
                self.call_on(backend, method, args)?
            }
            // `[email_ids, from_mailbox_id, …]`: the folder says where they are.
            "moveEmails" => self.call_on(self.owner(args[1].as_str().unwrap_or_default()), method, args)?,
            "send" | "sendLater" => self.call_on(self.owner(first["accountId"].as_str().unwrap_or_default()), method, args)?,
            // The device chain and server discovery stay with the primary backend.
            _ if method.starts_with("sync") && method != "syncNow" => self.primary.call(method, args)?,
            "discover" | "addAccount" => self.primary.call(method, args)?,
            _ => self.call_on(self.owner(first.as_str().unwrap_or_default()), method, args)?,
        };
        serde_json::from_value(result).map_err(|e| e.to_string())
    }

    /// `[query, limit, mailbox_ids]`: each backend searches its own folders.
    fn search(&self, args: &Value) -> Result<Value, String> {
        let Some(ids) = args[2].as_array() else { return self.everywhere("search", args) };
        let mut merged = vec![];
        for backend in self.backends() {
            let mine: Vec<&Value> = ids.iter().filter(|id| self.owner(id.as_str().unwrap_or_default()) == backend).collect();
            if !mine.is_empty() {
                let found: Value = self.call_on(backend, "search", json!([args[0], args[1], mine]))?;
                merged.extend(found.as_array().cloned().unwrap_or_default());
            }
        }
        Ok(Value::Array(merged))
    }

    /// The unified inbox of both backends, newest first, with a cursor for each.
    // ponytail: pages are merged as they come, so near a page boundary a slightly older thread of
    // one backend can show before a newer one of the other; a k-way merge if that bothers anyone.
    fn unified_threads(&self, mut args: Value) -> Result<Value, String> {
        let cursors: Cursors = args[3].as_str().and_then(|c| serde_json::from_str(c).ok()).unwrap_or_default();
        let mut threads = vec![];
        let mut next = Cursors::default();
        for (backend, position, done) in
            [(Backend::Primary, cursors.primary, cursors.primary_done), (Backend::Local, cursors.local, cursors.local_done)]
        {
            if done {
                match backend {
                    Backend::Primary => next.primary_done = true,
                    Backend::Local => next.local_done = true,
                }
                continue;
            }
            args[3] = json!(position);
            let page: Value = self.call_on(backend, "listThreads", args.clone())?;
            threads.extend(page["threads"].as_array().cloned().unwrap_or_default());
            let cursor = page["nextCursor"].as_str().map(str::to_owned);
            let done = cursor.is_none();
            match backend {
                Backend::Primary => (next.primary, next.primary_done) = (cursor, done),
                Backend::Local => (next.local, next.local_done) = (cursor, done),
            }
        }
        threads.sort_by(|a, b| b["lastReceivedAt"].as_f64().unwrap_or(0.0).total_cmp(&a["lastReceivedAt"].as_f64().unwrap_or(0.0)));
        let finished = next.primary_done && next.local_done;
        let next_cursor = if finished { Value::Null } else { json!(serde_json::to_string(&next).unwrap()) };
        Ok(json!({ "threads": threads, "nextCursor": next_cursor }))
    }

    pub fn image(&self, url: &str) -> Option<Vec<u8>> {
        self.primary.image(url)
    }

    pub fn download(&self, email_id: &str, index: u32) -> Result<std::path::PathBuf, String> {
        self.client(self.owner(email_id)).download(email_id.strip_prefix(LOCAL).unwrap_or(email_id), index)
    }

    pub fn upload(&self, account_id: &str, path: &Path) -> Result<String, String> {
        self.client(self.owner(account_id)).upload(path)
    }

    pub fn events(&self, sender: async_channel::Sender<CoreEvent>) {
        *self.events.lock().unwrap() = Some(sender.clone());
        for backend in self.backends() {
            self.client(backend).events(sender.clone());
        }
    }

    pub fn logout(&self) {
        self.primary.logout();
    }
}

#[cfg(test)]
mod tests {
    use super::{Cursors, find, from_local, to_local};
    use serde_json::json;

    #[test]
    fn local_ids_are_marked_and_unmarked() {
        let shown = from_local(json!([{"id": "3", "mailboxId": "1", "emailIds": ["7"], "subject": "3"}]));
        assert_eq!(shown, json!([{"id": "local:3", "mailboxId": "local:1", "emailIds": ["local:7"], "subject": "3"}]));
        assert_eq!(to_local(json!(["local:7", {"accountId": "local:a", "body": "local: hi"}])), json!(["7", {"accountId": "a", "body": "local: hi"}]));
    }

    #[test]
    fn finds_the_mailbox_of_a_scope_and_keeps_cursors_apart() {
        assert_eq!(find(&json!({"tag": "Mailbox", "inner": {"mailboxId": "m1"}}), "mailboxId"), Some(&json!("m1")));
        assert_eq!(find(&json!({"tag": "Unified"}), "mailboxId"), None);
        let cursors = Cursors { primary: None, local: Some("c".into()), primary_done: true, local_done: false };
        let back: Cursors = serde_json::from_str(&serde_json::to_string(&cursors).unwrap()).unwrap();
        assert_eq!(back, cursors);
    }
}
