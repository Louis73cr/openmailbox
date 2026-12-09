//! `mail-web` serves the web build; `mail-web user add|passwd|remove <name>` manages its users,
//! `mail-web session list|revoke <user>|revoke --all` their sessions.

use std::collections::HashMap;
use std::io::{BufRead, IsTerminal, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Command, ExitCode};

/// The environment, overridden by Home Assistant's options file (`HA_OPTIONS`, normally
/// `/data/options.json`): option `oidc_issuer` sets `OIDC_ISSUER`; empty options are ignored.
fn settings() -> HashMap<String, String> {
    let mut settings: HashMap<String, String> = std::env::vars().collect();
    let options = std::env::var("HA_OPTIONS").ok().and_then(|path| std::fs::read(path).ok());
    if let Some(serde_json::Value::Object(options)) = options.and_then(|bytes| serde_json::from_slice(&bytes).ok()) {
        for (key, value) in options {
            let value = match value {
                serde_json::Value::String(text) if !text.is_empty() => text,
                serde_json::Value::Bool(flag) => flag.to_string(),
                serde_json::Value::Number(number) => number.to_string(),
                _ => continue,
            };
            settings.insert(key.to_uppercase(), value);
        }
    }
    settings
}

fn options(settings: &HashMap<String, String>) -> Result<(mail_web::Options, String), String> {
    let get = |key: &str| settings.get(key).filter(|value| !value.is_empty()).cloned();
    let mode = get("MODE").unwrap_or_else(|| "full".into());
    let web_dir = match (mode.as_str(), settings.get("WEB_DIR")) {
        ("back", _) => None,
        ("full" | "front", Some(dir)) if dir.is_empty() => None,
        ("full" | "front", dir) => Some(dir.map_or("/web".into(), Into::into)),
        _ => return Err(format!("MODE: full, back or front (got {mode})")),
    };
    let remote_api = get("REMOTE_API");
    if mode == "front" && remote_api.is_none() {
        return Err("MODE=front needs REMOTE_API".into());
    }
    let oidc = match (get("OIDC_ISSUER"), get("OIDC_CLIENT_ID")) {
        (Some(issuer), Some(client_id)) => Some(mail_web::OidcConfig {
            issuer,
            client_id,
            client_secret: get("OIDC_CLIENT_SECRET"),
            discovery_url: get("OIDC_DISCOVERY_URL"),
        }),
        (None, None) => None,
        _ => return Err("OIDC needs both OIDC_ISSUER and OIDC_CLIENT_ID".into()),
    };
    let toggle = |key: &str| get(key).map_or(Ok(mail_web::Toggle::Auto), |value| value.parse().map_err(|e| format!("{key}: {e}")));
    let login = mail_web::LoginOptions {
        password: toggle("LOGIN_PASSWORD")?,
        passkey: toggle("LOGIN_PASSKEY")?,
        oidc: toggle("LOGIN_OIDC")?,
        oidc_name: get("OIDC_NAME"),
        auto_redirect: match get("OIDC_AUTO_REDIRECT").as_deref() {
            None | Some("false") => false,
            Some("true") => true,
            Some(other) => return Err(format!("OIDC_AUTO_REDIRECT: true or false (got {other:?})")),
        },
    };
    // A server keeps the whole mailbox by default; `recent` = the apps' 30 days, older on request.
    match get("SYNC_HISTORY").as_deref() {
        None | Some("all") => mail_ffi::set_full_history(true),
        Some("recent") => {}
        Some(other) => return Err(format!("SYNC_HISTORY: all or recent (got {other:?})")),
    }
    if get("OIDC_USER_CLAIM").is_some() {
        eprintln!("mail-web: OIDC_USER_CLAIM is ignored: OIDC users are named by issuer and `sub`");
    }
    let options = mail_web::Options {
        data_dir: get("DATA_DIR").unwrap_or_else(|| "/data".into()).into(),
        web_dir,
        user_header: get("USER_HEADER").unwrap_or_default(),
        trusted_proxies: mail_web::parse_proxies(&get("TRUSTED_PROXIES").unwrap_or_default()).map_err(|e| format!("TRUSTED_PROXIES: {e}"))?,
        single_user: get("SINGLE_USER"),
        oidc,
        public_url: get("PUBLIC_URL"),
        plaintext_secrets: matches!(get("SECRETS_ENCRYPTION").as_deref(), Some("off" | "false" | "0" | "no")),
        frame_ancestors: get("FRAME_ANCESTORS").unwrap_or_default(),
        base_path: get("BASE_PATH").unwrap_or_default(),
        remote_api,
        // Never the machine's name by default: a container's hostname says nothing to users.
        server_name: get("SERVER_NAME").unwrap_or_default(),
        login,
        signup: get("SIGNUP").map_or(Ok(mail_web::Signup::On), |value| value.parse().map_err(|e| format!("SIGNUP: {e}")))?,
        ..mail_web::Options::default()
    };
    Ok((options, get("LISTEN").unwrap_or_else(|| "0.0.0.0:8080".into())))
}

/// From the terminal without echo, or the next line of stdin (scripts).
fn read_password(prompt: &str) -> String {
    let terminal = std::io::stdin().is_terminal();
    if terminal {
        eprint!("{prompt} : ");
        let _ = std::io::stderr().flush();
        let _ = Command::new("stty").arg("-echo").status();
    }
    let mut password = String::new();
    let _ = std::io::stdin().lock().read_line(&mut password);
    if terminal {
        let _ = Command::new("stty").arg("echo").status();
        eprintln!();
    }
    password.trim_end_matches(['\r', '\n']).to_owned()
}

/// `passwd`: the old password re-wraps the user's vault (IMAP passwords and the server's sync
/// device survive). Left empty (forgotten), the vault is set aside at their next sign-in.
fn change_password(root: &Path, name: &str) -> Result<(), String> {
    let has_vault = root.join(name).join("vault.json").exists();
    let old = if has_vault { read_password("Ancien mot de passe (vide si oublié)") } else { String::new() };
    if !old.is_empty() && !mail_web::password_matches(root, name, &old) {
        return Err("ancien mot de passe incorrect".into());
    }
    let new = read_password("Nouveau mot de passe");
    if new.len() < 8 {
        return Err("mot de passe trop court (8 caractères minimum)".into());
    }
    if !old.is_empty() {
        mail_web::rewrap_vault(&root.join(name), &old, &new)?;
    } else if has_vault {
        eprintln!("ancien mot de passe inconnu : les mots de passe IMAP gardés et l'appareil de synchro du serveur seront mis de côté à la prochaine connexion");
    }
    mail_web::set_password(root, name, &new).map_err(|e| e.to_string())
}

fn users(root: &Path, args: &[String]) -> ExitCode {
    let (Some(action), Some(name)) = (args.first(), args.get(1)) else {
        eprintln!("usage: mail-web user add|passwd|remove <name>   (DATA_DIR={})", root.display());
        return ExitCode::FAILURE;
    };
    if !mail_web::valid_password_user(name) {
        eprintln!("nom invalide : lettres, chiffres et ._-@, sans point au début, ni oidc-… ni proxy-…");
        return ExitCode::FAILURE;
    }
    let result = match action.as_str() {
        "add" => {
            let password = read_password("Mot de passe");
            if password.len() < 8 {
                eprintln!("mot de passe trop court (8 caractères minimum)");
                return ExitCode::FAILURE;
            }
            mail_web::set_password(root, name, &password)
        }
        "passwd" if !mail_web::load_users(root).contains_key(name) => {
            eprintln!("{name} n'existe pas");
            return ExitCode::FAILURE;
        }
        "passwd" => change_password(root, name).map_err(std::io::Error::other),
        "remove" => mail_web::remove_user(root, name).map(|removed| {
            if !removed {
                eprintln!("{name} n'existe pas");
            }
        }),
        _ => {
            eprintln!("action inconnue : {action}");
            return ExitCode::FAILURE;
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

/// Users are directory names: `louis`, `oidc-1a2b3c4d-<sub>`, `proxy-<name>` (see `session list`).
/// A running server sees the change at its next request.
fn sessions(root: &Path, args: &[String]) -> ExitCode {
    let sessions = mail_web::Sessions::open(root);
    match (args.first().map(String::as_str), args.get(1).map(String::as_str)) {
        (Some("list"), None) => {
            for (user, oidc, expires) in sessions.list() {
                println!("{user}\t{}\texpire {expires}", if oidc { "oidc" } else { "mot de passe" });
            }
        }
        (Some("revoke"), Some("--all")) => println!("{} session(s) révoquée(s)", sessions.revoke(None)),
        (Some("revoke"), Some(user)) => println!("{} session(s) révoquée(s)", sessions.revoke(Some(user))),
        _ => {
            eprintln!("usage: mail-web session list | revoke <user> | revoke --all   (DATA_DIR={})", root.display());
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

#[tokio::main]
async fn main() -> ExitCode {
    let settings = settings();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let data_dir = settings.get("DATA_DIR").filter(|dir| !dir.is_empty()).cloned().unwrap_or_else(|| "/data".into());
    match args.first().map(String::as_str) {
        Some("user") => return users(Path::new(&data_dir), &args[1..]),
        Some("session") => return sessions(Path::new(&data_dir), &args[1..]),
        _ => {}
    }
    let router = match options(&settings).and_then(|(options, listen)| Ok((mail_web::router(options)?, listen))) {
        Ok(router) => router,
        Err(error) => {
            eprintln!("mail-web: {error}");
            return ExitCode::FAILURE;
        }
    };
    let (router, address) = router;
    let listener = match tokio::net::TcpListener::bind(&address).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("mail-web: {address}: {error}");
            return ExitCode::FAILURE;
        }
    };
    println!("open mailbox web on {address}");
    axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .unwrap();
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_and_unsafe_settings() {
        let set = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let (defaults, _) = options(&set(&[])).unwrap();
        assert_eq!(defaults.web_dir.as_deref(), Some(Path::new("/web")));
        assert!(options(&set(&[("MODE", "back")])).unwrap().0.web_dir.is_none());
        assert!(options(&set(&[("WEB_DIR", "")])).unwrap().0.web_dir.is_none());
        assert!(options(&set(&[("MODE", "front")])).is_err());
        assert!(options(&set(&[("MODE", "sideways")])).is_err());
        assert!(options(&set(&[("OIDC_ISSUER", "https://idp")])).is_err());
        assert!(options(&set(&[("LOGIN_PASSWORD", "maybe")])).is_err());
        assert!(options(&set(&[("OIDC_AUTO_REDIRECT", "yes")])).is_err());
        let (login, _) = options(&set(&[("LOGIN_PASSWORD", "off"), ("LOGIN_PASSKEY", "on"), ("OIDC_AUTO_REDIRECT", "true"), ("OIDC_NAME", "Croci Connect")])).unwrap();
        assert_eq!((login.login.password, login.login.passkey, login.login.oidc), (mail_web::Toggle::Off, mail_web::Toggle::On, mail_web::Toggle::Auto));
        assert!(login.login.auto_redirect && login.login.oidc_name.as_deref() == Some("Croci Connect"));
        // LOGIN_OIDC=on without a browser sign-in configured: refused at start.
        assert!(mail_web::router(options(&set(&[("LOGIN_OIDC", "on")])).unwrap().0).is_err());
        assert!(options(&set(&[("SECRETS_ENCRYPTION", "off")])).unwrap().0.plaintext_secrets);
        assert!(!options(&set(&[])).unwrap().0.plaintext_secrets);
        // Proxy header without trusted proxies: refused at start.
        let (unsafe_header, _) = options(&set(&[("USER_HEADER", "x-remote-user-name")])).unwrap();
        assert!(mail_web::router(unsafe_header).is_err());
        let (http_issuer, _) = options(&set(&[("OIDC_ISSUER", "http://idp.example"), ("OIDC_CLIENT_ID", "c")])).unwrap();
        assert!(mail_web::router(http_issuer).is_err());
        let (http_remote, _) = options(&set(&[("REMOTE_API", "http://mail.example")])).unwrap();
        assert!(mail_web::router(http_remote).is_err());
    }
}
