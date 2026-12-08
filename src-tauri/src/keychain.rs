mod bundle;
mod legacy;
mod security_cli;

use bundle::{Access, Bundle, TokenRead, TokenStore};
use security_framework::base::Error as SecError;
use security_framework::os::macos::keychain::SecKeychain;
use security_framework::passwords::{
    delete_generic_password, get_generic_password, set_generic_password,
};
use security_framework_sys::base::errSecItemNotFound;
use serde_json::Value;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};
use tauri::Emitter;
use tauri_plugin_store::StoreExt;

/// One item holds the tokens of both forges, keyed by forge and account. Each
/// release is ad-hoc signed, so macOS asks once per item after an update: one
/// item means one dialog instead of one per forge.
const SERVICE: &str = "com.beacon.notifications";
const ITEM_ACCOUNT: &str = "tokens";
/// The security tool's item. It must not be the same item as `ITEM_ACCOUNT`:
/// `add-generic-password -U` would update that one in place, keep its owner and
/// its prompts, and moving between the backends would delete what it just wrote.
const TOOL_ITEM_ACCOUNT: &str = "tokens-security-tool";

/// settings.json key of the app version whose build last re-created the item.
const BOUND_VERSION_KEY: &str = "keychain-bound-version";

/// settings.json key of the chosen backend, `"security"` or absent. Its own key
/// rather than part of the frontend's `settings` object, which the frontend
/// rewrites as a whole and Rust must read before any webview exists.
const BACKEND_KEY: &str = "keychain-backend";
const BACKEND_SECURITY: &str = "security";

/// `errSecInteractionNotAllowed` (SecBase.h): a read that would have shown the
/// authorization dialog while user interaction is switched off.
const ERR_SEC_INTERACTION_NOT_ALLOWED: i32 = -25308;

/// What a refused silent read looks like to the frontend. A fixed string,
/// because Tauri hands command errors over as plain strings.
const LOCKED: &str = "keychain_locked";

type Tokens = TokenStore<fn(Access) -> Result<Bundle, String>, fn(&Bundle) -> Result<(), String>>;

static TOKENS: LazyLock<Tokens> = LazyLock::new(|| TokenStore::new(load_tokens, persist_tokens));

/// Only these two forge identifiers may reach the Keychain. Without this
/// allowlist a compromised or XSS'd webview could pass an attacker-chosen
/// forge key and store tokens that do not belong to a connection.
fn check_forge(forge: &str) -> Result<(), String> {
    match forge {
        "github" | "gitlab" => Ok(()),
        _ => Err(format!("unknown forge: {forge}")),
    }
}

/// `disable_user_interaction` is a process-wide switch, so every read holds
/// this lock: a silent read must not make a read the user asked for fail.
static READ: Mutex<()> = Mutex::new(());

fn read_item(service: &str, account: &str, access: Access) -> Result<Vec<u8>, SecError> {
    let _serial = READ.lock().unwrap_or_else(PoisonError::into_inner);
    let _no_dialog = match access {
        Access::Silent => Some(SecKeychain::disable_user_interaction()?),
        Access::Interactive => None,
    };
    get_generic_password(service, account)
}

/// The error text a read failure is reported with: `LOCKED` for a silent read
/// that was refused, the system's own message otherwise.
fn error_text(code: i32, message: String) -> String {
    if code == ERR_SEC_INTERACTION_NOT_ALLOWED {
        LOCKED.to_string()
    } else {
        message
    }
}

/// Read the combined item. A missing item is an empty bundle; a failed read
/// (refused silent read, denied prompt, locked keychain) is `Err`, so callers
/// can tell "never connected" apart from "temporarily unavailable" and an
/// update never overwrites content it could not read.
///
/// Content that is not a bundle is treated as empty. It cannot be repaired,
/// and refusing it would leave the user unable to save a token at all.
fn load_item(service: &str, account: &str, access: Access) -> Result<Bundle, String> {
    crate::debug_log::info("keychain", "reading token item from Keychain");
    match read_item(service, account, access) {
        Ok(bytes) => Ok(parse_or_empty(&bytes)),
        Err(e) if e.code() == errSecItemNotFound => Ok(Bundle::new()),
        Err(e) => Err(error_text(e.code(), e.to_string())),
    }
}

fn parse_or_empty(bytes: &[u8]) -> Bundle {
    bundle::parse(bytes).unwrap_or_else(|e| {
        crate::debug_log::error("keychain", &format!("{e}, starting with an empty one"));
        Bundle::new()
    })
}

/// Write the combined item. Without any token left the item is removed rather
/// than kept as an empty shell that still asks for access.
fn persist_item(service: &str, account: &str, bundle: &Bundle) -> Result<(), String> {
    if bundle.is_empty() {
        return delete_item(service, account).map_err(|e| e.to_string());
    }
    let bytes = bundle::serialize(bundle)?;
    set_generic_password(service, account, &bytes).map_err(|e| e.to_string())
}

/// Where the combined item lives. The item the security tool creates trusts the
/// tool itself, so reading it needs no dialog and `access` only matters for the
/// system Keychain.
#[derive(Clone, Copy, PartialEq)]
enum Backend {
    Keychain,
    SecurityTool,
}

/// Set once at startup from settings.json and by `keychain_set_backend`.
static USE_SECURITY_TOOL: AtomicBool = AtomicBool::new(false);

fn backend() -> Backend {
    if USE_SECURITY_TOOL.load(Ordering::Relaxed) {
        Backend::SecurityTool
    } else {
        Backend::Keychain
    }
}

fn load_from(backend: Backend, access: Access) -> Result<Bundle, String> {
    match backend {
        Backend::Keychain => load_item(SERVICE, ITEM_ACCOUNT, access),
        Backend::SecurityTool => security_cli::read(SERVICE, TOOL_ITEM_ACCOUNT)
            .map(|bytes| bytes.map_or_else(Bundle::new, |bytes| parse_or_empty(&bytes))),
    }
}

fn persist_to(backend: Backend, bundle: &Bundle) -> Result<(), String> {
    match backend {
        Backend::Keychain => persist_item(SERVICE, ITEM_ACCOUNT, bundle),
        Backend::SecurityTool if bundle.is_empty() => {
            security_cli::delete(SERVICE, TOOL_ITEM_ACCOUNT)
        }
        Backend::SecurityTool => {
            security_cli::write(SERVICE, TOOL_ITEM_ACCOUNT, &bundle::serialize(bundle)?)
        }
    }
}

fn remove_from(backend: Backend) -> Result<(), String> {
    match backend {
        Backend::Keychain => delete_item(SERVICE, ITEM_ACCOUNT).map_err(|e| e.to_string()),
        Backend::SecurityTool => security_cli::delete(SERVICE, TOOL_ITEM_ACCOUNT),
    }
}

fn load_tokens(access: Access) -> Result<Bundle, String> {
    load_from(backend(), access)
}

fn persist_tokens(bundle: &Bundle) -> Result<(), String> {
    persist_to(backend(), bundle)
}

/// Read the token of an old per-forge item. A missing item is `Ok(None)`.
fn get_legacy(service: &str, account: &str, access: Access) -> Result<Option<String>, SecError> {
    match read_item(service, account, access) {
        Ok(bytes) => Ok(String::from_utf8(bytes).ok()),
        Err(e) if e.code() == errSecItemNotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Remove a Keychain item. A missing item counts as success, matching the
/// idempotent-delete semantics used elsewhere in the app (see
/// `export::remove_if_exists`).
fn delete_item(service: &str, account: &str) -> Result<(), SecError> {
    match delete_generic_password(service, account) {
        Ok(()) => Ok(()),
        Err(e) if e.code() == errSecItemNotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn put(forge: &str, account: &str, token: String) -> Result<(), String> {
    check_forge(forge)?;
    TOKENS.update(Access::Interactive, |bundle| {
        bundle::set_token(bundle, forge, account, token);
    })
}

// ── Tauri commands (frontend-facing) ────────────────────────────
//
// `async` runs these synchronous functions on the thread pool. They can wait
// for the authorization dialog another caller is showing, and on the main
// thread that would freeze the UI.

#[tauri::command(async)]
pub fn keychain_set_token(forge: String, account: String, token: String) -> Result<(), String> {
    put(&forge, &account, token)
}

#[tauri::command(async)]
pub fn keychain_get_token(forge: String, account: String) -> Result<Option<String>, String> {
    get_token(&forge, &account)
}

#[tauri::command(async)]
pub fn keychain_delete_token(forge: String, account: String) -> Result<(), String> {
    check_forge(&forge)?;
    TOKENS.update(Access::Interactive, |bundle| {
        bundle::remove_token(bundle, &forge, &account);
    })
}

/// The user's click on "Unlock". The only place besides a save that may show
/// the authorization dialog: it moves the tokens of the old per-forge items
/// into the combined item, which needs their dialogs, and reads the combined
/// item with the dialog allowed. A refused read stays an error so the
/// frontend keeps offering the unlock.
#[tauri::command(async)]
pub fn keychain_unlock(app: tauri::AppHandle) -> Result<(), String> {
    let result = match migrate_legacy_items(&app, Access::Interactive) {
        Some(skipped) => Err(skipped),
        None => TOKENS.unlock(),
    };
    match result {
        Ok(()) => {
            rebind_to_running_build(&app);
            let _ = app.emit("connections:changed", ());
            Ok(())
        }
        Err(e) => {
            TOKENS.refuse(LOCKED);
            Err(e)
        }
    }
}

/// The setting that moves the tokens to the other backend. They are written
/// there first and the choice is saved next, so a failure up to that point
/// leaves the old item in charge, and the old item goes only once the new one
/// is in place. A failed save takes the new item out again.
fn move_tokens(
    bundle: &Bundle,
    write_new: impl FnOnce(&Bundle) -> Result<(), String>,
    remove_new: impl FnOnce() -> Result<(), String>,
    save_choice: impl FnOnce() -> Result<(), String>,
    remove_old: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    write_new(bundle)?;
    if let Err(e) = save_choice() {
        if let Err(rollback) = remove_new() {
            crate::debug_log::error("keychain", &format!("rollback failed: {rollback}"));
        }
        return Err(e);
    }
    if let Err(e) = remove_old() {
        crate::debug_log::error("keychain", &format!("the old item stays: {e}"));
    }
    Ok(())
}

#[tauri::command(async)]
pub fn keychain_uses_security_tool() -> bool {
    backend() == Backend::SecurityTool
}

/// Moves the tokens between the system Keychain and the `security` tool. The
/// read from the old backend is the user's click, so it may show the dialog.
#[tauri::command(async)]
pub fn keychain_set_backend(app: tauri::AppHandle, use_security_tool: bool) -> Result<(), String> {
    let from = backend();
    let to = if use_security_tool {
        Backend::SecurityTool
    } else {
        Backend::Keychain
    };
    if from == to {
        return Ok(());
    }
    let store = app.store("settings.json").map_err(|e| e.to_string())?;

    TOKENS.switch(|cached| {
        let bundle = match cached {
            Some(bundle) => bundle,
            None => load_from(from, Access::Interactive)?,
        };
        move_tokens(
            &bundle,
            |bundle| persist_to(to, bundle),
            || remove_from(to),
            || {
                let previous = [BACKEND_KEY, BOUND_VERSION_KEY].map(|key| (key, store.get(key)));
                if use_security_tool {
                    store.set(BACKEND_KEY, BACKEND_SECURITY);
                } else {
                    store.delete(BACKEND_KEY);
                    // The item was just created by the running build.
                    store.set(BOUND_VERSION_KEY, app.package_info().version.to_string());
                }
                store
                    .save()
                    .inspect_err(|_| {
                        for (key, value) in &previous {
                            match value {
                                Some(value) => store.set(*key, value.clone()),
                                None => {
                                    store.delete(*key);
                                }
                            }
                        }
                    })
                    .map_err(|e| e.to_string())
            },
            || remove_from(from),
        )?;
        USE_SECURITY_TOOL.store(use_security_tool, Ordering::Relaxed);
        Ok(bundle)
    })?;
    let _ = app.emit("connections:changed", ());
    Ok(())
}

/// After an update the item still names the previous build, and a plain
/// "Allow" would ask again on every launch. The first unlock of a new version
/// re-creates the item, which makes the running build its owner. The version is
/// only recorded once that worked. A failed re-add is written back by the
/// next read or update, the tokens stay in memory until then.
fn rebind_to_running_build(app: &tauri::AppHandle) {
    if backend() == Backend::SecurityTool {
        return;
    }
    let Ok(store) = app.store("settings.json") else {
        return;
    };
    let version = app.package_info().version.to_string();
    if store
        .get(BOUND_VERSION_KEY)
        .as_ref()
        .and_then(Value::as_str)
        == Some(version.as_str())
    {
        return;
    }

    let result = TOKENS.rebind(|| delete_item(SERVICE, ITEM_ACCOUNT).map_err(|e| e.to_string()));
    if let Err(e) = result {
        crate::debug_log::error("keychain", &format!("rebinding the item failed: {e}"));
        return;
    }
    store.set(BOUND_VERSION_KEY, version);
    if let Err(e) = store.save() {
        crate::debug_log::error("keychain", &format!("saving the bound version failed: {e}"));
    }
}

// ── Backend read path (polling) ─────────────────────────────────

/// Resolves a token without ever showing the authorization dialog: a read
/// macOS would have asked for fails with `keychain_locked`. Blocking on the
/// first call, so callers on the async poll loop run this via
/// `tauri::async_runtime::spawn_blocking`. Later calls are served from memory.
pub(crate) fn get_token(forge: &str, account: &str) -> TokenRead {
    check_forge(forge)?;
    TOKENS.get(forge, account)
}

// ── Startup migration ────────────────────────────────────────────

/// Bring the stored tokens up to the current layout. Runs once per launch, in
/// `setup()`, before any webview loads: a frontend-side migration would race
/// between the settings and main webviews, which both call
/// `initializeConnections()`, and the poll loop must not read the combined
/// item before the old tokens are in it.
///
/// Every step is idempotent and leaves its source in place when something
/// fails, so it simply runs again on the next launch. The old items are read
/// without a dialog here: if macOS would ask, they wait for the user's unlock.
pub fn init(app: &tauri::App) {
    if let Ok(store) = app.store("settings.json") {
        let chosen = store.get(BACKEND_KEY);
        if chosen.as_ref().and_then(Value::as_str) == Some(BACKEND_SECURITY) {
            USE_SECURITY_TOOL.store(true, Ordering::Relaxed);
        }
    }
    migrate_plaintext(app, "github-config", "github", |_| {
        Some("github.com".to_string())
    });
    migrate_plaintext(app, "gitlab-config", "gitlab", |config| {
        config
            .get("baseUrl")
            .and_then(Value::as_str)
            .and_then(host_from_url)
    });
    if migrate_legacy_items(app.handle(), Access::Silent).as_deref() == Some(LOCKED) {
        TOKENS.refuse(LOCKED);
    }
}

/// Move a plaintext token still embedded in `settings.json` (written by a
/// version predating the Keychain migration) into the Keychain, and rewrite
/// the stored config without it. The trigger is "a `token` key is present in
/// the blob", so after a successful migration later launches are a no-op.
fn migrate_plaintext(
    app: &tauri::App,
    key: &str,
    forge: &str,
    host_of: impl Fn(&Value) -> Option<String>,
) {
    let Ok(store) = app.store("settings.json") else {
        return;
    };
    let Some(config) = store.get(key) else {
        return;
    };
    let Some((account, token, rewritten)) = strip_token(&config, &host_of) else {
        return;
    };

    // Never remove the token from settings.json unless the Keychain write
    // actually succeeded — losing a credential is worse than leaving the
    // interim plaintext copy around for one more launch.
    if let Err(e) = put(forge, &account, token) {
        crate::debug_log::error(
            "keychain",
            &format!("migration: failed to store {forge} token in Keychain: {e}"),
        );
        return;
    }

    store.set(key, rewritten);
    if let Err(e) = store.save() {
        crate::debug_log::error(
            "keychain",
            &format!("migration: failed to save settings.json after migrating {forge}: {e}"),
        );
    }
}

/// Move the tokens of the old per-forge items into the combined item. Returns
/// why an item could not be moved (`LOCKED` for a refused silent read), so the
/// caller keeps offering the unlock instead of reporting a missing token.
fn migrate_legacy_items(app: &tauri::AppHandle, access: Access) -> Option<String> {
    let Ok(store) = app.store("settings.json") else {
        return None;
    };
    let skipped = RefCell::new(None);
    let items = legacy::items(
        store.get("github-config").as_ref(),
        store.get("gitlab-config").as_ref(),
    );

    let result = legacy::migrate(
        &items,
        |item| {
            get_legacy(item.service, &item.account, access)
                .inspect_err(|e| {
                    let message = error_text(e.code(), e.to_string());
                    let level = if e.code() == ERR_SEC_INTERACTION_NOT_ALLOWED {
                        "info"
                    } else {
                        "error"
                    };
                    skipped.borrow_mut().get_or_insert_with(|| message.clone());
                    crate::debug_log::write(
                        level,
                        "keychain",
                        &format!(
                            "migration: cannot read the old {} item: {message}",
                            item.forge
                        ),
                    );
                })
                .ok()
                .flatten()
        },
        |tokens| {
            TOKENS.update(access, |bundle| {
                for (item, token) in tokens {
                    bundle::set_token_if_absent(bundle, item.forge, &item.account, token.clone());
                }
            })
        },
        |item| {
            if let Err(e) = delete_item(item.service, &item.account) {
                crate::debug_log::error(
                    "keychain",
                    &format!(
                        "migration: failed to remove the old {} item: {e}",
                        item.forge
                    ),
                );
            }
        },
    );
    match result {
        Ok(0) => {}
        Ok(count) => crate::debug_log::info(
            "keychain",
            &format!("migrated {count} token(s) into the combined item"),
        ),
        Err(e) => {
            crate::debug_log::error(
                "keychain",
                &format!("migration of the old items failed: {e}"),
            );
            skipped.borrow_mut().get_or_insert(e);
        }
    }
    skipped.into_inner()
}

/// Pure transform: given the raw JSON blob stored under `github-config` or
/// `gitlab-config`, returns `(keychainAccount, token, rewritten-config)` when
/// a non-empty plaintext token is present, or `None` when there is nothing
/// to migrate (already migrated, or malformed).
fn strip_token(
    config: &Value,
    host_of: &impl Fn(&Value) -> Option<String>,
) -> Option<(String, String, Value)> {
    let obj = config.as_object()?;
    let token = obj.get("token")?.as_str()?;
    if token.is_empty() {
        return None;
    }

    let username = obj
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let host = host_of(config).unwrap_or_else(|| "unknown".to_string());
    let account = format!("{username}@{host}");

    let mut rewritten = obj.clone();
    rewritten.remove("token");
    rewritten.insert(
        "keychainAccount".to_string(),
        Value::String(account.clone()),
    );

    Some((account, token.to_string(), Value::Object(rewritten)))
}

/// Host, including a non-default port. Two self-hosted GitLab instances on
/// the same host but different ports must not collapse onto one Keychain
/// account.
fn host_from_url(base_url: &str) -> Option<String> {
    let url = url::Url::parse(base_url).ok()?;
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn github_host(_: &Value) -> Option<String> {
        Some("github.com".to_string())
    }

    fn gitlab_host(config: &Value) -> Option<String> {
        config
            .get("baseUrl")
            .and_then(Value::as_str)
            .and_then(host_from_url)
    }

    #[test]
    fn a_refused_silent_read_is_reported_as_locked() {
        assert_eq!(
            error_text(
                ERR_SEC_INTERACTION_NOT_ALLOWED,
                "user interaction is not allowed".into()
            ),
            LOCKED
        );
    }

    #[test]
    fn other_read_failures_keep_the_system_message() {
        assert_eq!(error_text(-128, "user canceled".into()), "user canceled");
        assert_eq!(error_text(-25293, "auth failed".into()), "auth failed");
    }

    #[test]
    fn the_security_tool_has_an_item_of_its_own() {
        assert_ne!(TOOL_ITEM_ACCOUNT, ITEM_ACCOUNT);
    }

    #[test]
    fn move_tokens_writes_saves_and_only_then_removes_the_old_item() {
        let log = RefCell::new(Vec::new());
        let step = |name: &'static str| {
            log.borrow_mut().push(name);
            Ok(())
        };

        let result = move_tokens(
            &Bundle::new(),
            |_| step("write"),
            || step("rollback"),
            || step("save"),
            || step("remove old"),
        );

        assert_eq!(result, Ok(()));
        assert_eq!(log.into_inner(), vec!["write", "save", "remove old"]);
    }

    #[test]
    fn move_tokens_keeps_the_old_item_when_the_write_fails() {
        let result = move_tokens(
            &Bundle::new(),
            |_| Err("no".to_string()),
            || panic!("nothing to roll back"),
            || panic!("must not save"),
            || panic!("must not remove"),
        );

        assert_eq!(result, Err("no".to_string()));
    }

    #[test]
    fn move_tokens_takes_the_new_item_out_when_the_choice_cannot_be_saved() {
        let rolled_back = RefCell::new(false);

        let result = move_tokens(
            &Bundle::new(),
            |_| Ok(()),
            || {
                *rolled_back.borrow_mut() = true;
                Ok(())
            },
            || Err("disk".to_string()),
            || panic!("must not remove"),
        );

        assert_eq!(result, Err("disk".to_string()));
        assert!(rolled_back.into_inner());
    }

    #[test]
    fn move_tokens_succeeds_when_the_old_item_cannot_be_removed() {
        let result = move_tokens(
            &Bundle::new(),
            |_| Ok(()),
            || Ok(()),
            || Ok(()),
            || Err("busy".to_string()),
        );

        assert_eq!(result, Ok(()));
    }

    #[test]
    fn check_forge_allows_only_the_two_known_forges() {
        assert_eq!(check_forge("github"), Ok(()));
        assert_eq!(check_forge("gitlab"), Ok(()));
        assert!(check_forge("").is_err());
        assert!(check_forge("Github").is_err());
        assert!(check_forge("../other").is_err());
        assert!(check_forge("com.apple.something").is_err());
    }

    #[test]
    fn strip_token_extracts_account_and_token_and_removes_token() {
        let config = json!({ "type": "pat", "username": "octocat", "token": "ghp_abc123" });
        let (account, token, rewritten) = strip_token(&config, &github_host).unwrap();
        assert_eq!(account, "octocat@github.com");
        assert_eq!(token, "ghp_abc123");
        assert!(rewritten.as_object().unwrap().get("token").is_none());
        assert_eq!(rewritten["keychainAccount"], "octocat@github.com");
        assert_eq!(rewritten["username"], "octocat");
    }

    #[test]
    fn strip_token_derives_host_from_self_hosted_gitlab_base_url() {
        let config = json!({
            "type": "pat",
            "username": "kmichalik",
            "baseUrl": "https://gitlab.example.com/api/v4",
            "token": "glpat-xyz"
        });
        let (account, token, _) = strip_token(&config, &gitlab_host).unwrap();
        assert_eq!(account, "kmichalik@gitlab.example.com");
        assert_eq!(token, "glpat-xyz");
    }

    #[test]
    fn strip_token_is_none_when_already_migrated() {
        let config = json!({ "type": "pat", "username": "octocat", "keychainAccount": "octocat@github.com" });
        assert!(strip_token(&config, &github_host).is_none());
    }

    #[test]
    fn strip_token_is_none_for_an_empty_token() {
        let config = json!({ "username": "octocat", "token": "" });
        assert!(strip_token(&config, &github_host).is_none());
    }

    #[test]
    fn strip_token_falls_back_to_unknown_username() {
        let config = json!({ "token": "ghp_abc123" });
        let (account, _, _) = strip_token(&config, &github_host).unwrap();
        assert_eq!(account, "unknown@github.com");
    }

    #[test]
    fn strip_token_is_none_for_a_malformed_blob() {
        assert!(strip_token(&json!("not an object"), &github_host).is_none());
        assert!(strip_token(&json!(null), &github_host).is_none());
    }

    #[test]
    fn host_from_url_strips_scheme_and_path_but_keeps_a_non_default_port() {
        assert_eq!(
            host_from_url("https://gitlab.example.com/api/v4"),
            Some("gitlab.example.com".to_string())
        );
        assert_eq!(
            host_from_url("https://gitlab.example.com:8443"),
            Some("gitlab.example.com:8443".to_string())
        );
        // The scheme's default port is not "non-default", so it's omitted,
        // matching the JS side's `URL.host` behavior (WHATWG URL spec).
        assert_eq!(
            host_from_url("https://gitlab.example.com:443"),
            Some("gitlab.example.com".to_string())
        );
        assert_eq!(host_from_url("not a url"), None);
    }

    #[test]
    fn host_from_url_distinguishes_same_host_different_ports() {
        assert_ne!(
            host_from_url("https://gitlab.example.com:8080"),
            host_from_url("https://gitlab.example.com:9090")
        );
    }

    // Round-trip against the real Keychain. Ignored by default: the test
    // binary is ad-hoc signed and its cdhash changes on every build, so a
    // real Keychain access raises an interactive authorization dialog and
    // would hang CI. Run manually with `cargo test -- --ignored keychain`.
    #[test]
    #[ignore]
    fn bundle_round_trip_against_the_real_keychain() {
        let service = format!("com.beacon.notifications.test-{}", std::process::id());
        let account = "roundtrip-test";
        let mut stored = Bundle::new();
        bundle::set_token(&mut stored, "github", "octocat@github.com", "secret".into());

        assert_eq!(
            load_item(&service, account, Access::Interactive),
            Ok(Bundle::new())
        );
        persist_item(&service, account, &stored).unwrap();
        assert_eq!(
            load_item(&service, account, Access::Interactive),
            Ok(stored.clone())
        );

        bundle::set_token(&mut stored, "gitlab", "me@gitlab.com", "updated".into());
        persist_item(&service, account, &stored).unwrap();
        assert_eq!(
            load_item(&service, account, Access::Interactive),
            Ok(stored)
        );

        delete_item(&service, account).unwrap();
        assert_eq!(
            load_item(&service, account, Access::Interactive),
            Ok(Bundle::new())
        );
    }
}
