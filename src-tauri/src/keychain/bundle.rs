use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// forge -> account -> token. Both forges share one Keychain item, so an
/// update needs one authorization dialog instead of one per forge.
pub(super) type Bundle = BTreeMap<String, BTreeMap<String, String>>;
pub(super) type TokenRead = Result<Option<String>, String>;
type BundleRead = Result<Bundle, String>;

/// Whether a read may show the macOS authorization dialog. Background reads
/// (startup, polling) must not: a dialog nobody asked for is easy to miss and
/// stays open until someone answers it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Access {
    Silent,
    Interactive,
}

/// The error text must not repeat the content: serde_json quotes the offending
/// value, and that value can be a token.
pub(super) fn parse(bytes: &[u8]) -> Result<Bundle, String> {
    serde_json::from_slice(bytes).map_err(|_| "unreadable token item".to_string())
}

pub(super) fn serialize(bundle: &Bundle) -> Result<Vec<u8>, String> {
    serde_json::to_vec(bundle).map_err(|e| e.to_string())
}

pub(super) fn set_token(bundle: &mut Bundle, forge: &str, account: &str, token: String) {
    bundle
        .entry(forge.to_string())
        .or_default()
        .insert(account.to_string(), token);
}

/// For the migration of old items: a token the user saved after a half-finished
/// migration is newer than the old item and wins.
pub(super) fn set_token_if_absent(bundle: &mut Bundle, forge: &str, account: &str, token: String) {
    bundle
        .entry(forge.to_string())
        .or_default()
        .entry(account.to_string())
        .or_insert(token);
}

pub(super) fn remove_token(bundle: &mut Bundle, forge: &str, account: &str) {
    if let Some(accounts) = bundle.get_mut(forge) {
        accounts.remove(account);
        if accounts.is_empty() {
            bundle.remove(forge);
        }
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// In-memory copy of the Keychain item. The poll loop and the frontend never
/// trigger more than one read per launch, and every read is a chance for an
/// authorization dialog. The lock stays held during a read on purpose: a second
/// caller waits for the first instead of raising a second dialog.
///
/// A failed read is kept as well and only replaced by a later `update` or
/// `unlock`, so a denied or skipped prompt does not come back on every poll.
/// Only those two, which a user triggers, may read with the dialog allowed.
pub(super) struct TokenStore<L, P> {
    state: Mutex<Option<BundleRead>>,
    /// The cached tokens are not in the Keychain: a rebind deleted the item
    /// and could not add it again. Written back on the next read or update.
    unsaved: AtomicBool,
    load: L,
    persist: P,
}

impl<L, P> TokenStore<L, P>
where
    L: Fn(Access) -> BundleRead,
    P: Fn(&Bundle) -> Result<(), String>,
{
    pub(super) fn new(load: L, persist: P) -> Self {
        Self {
            state: Mutex::new(None),
            unsaved: AtomicBool::new(false),
            load,
            persist,
        }
    }

    pub(super) fn get(&self, forge: &str, account: &str) -> TokenRead {
        let mut state = locked(&self.state);
        self.write_back(&state);
        match state.get_or_insert_with(|| (self.load)(Access::Silent)) {
            Ok(bundle) => Ok(bundle.get(forge).and_then(|a| a.get(account)).cloned()),
            Err(e) => Err(e.clone()),
        }
    }

    /// Applies `change` to the stored bundle and persists the result. The cache
    /// only takes the new value once `persist` succeeded. A failed earlier read
    /// is retried here, since an update is a user action, and the update is
    /// refused while the item cannot be read: writing without its current
    /// content would drop the other forge's token.
    pub(super) fn update(
        &self,
        access: Access,
        change: impl FnOnce(&mut Bundle),
    ) -> Result<(), String> {
        let mut state = locked(&self.state);
        self.write_back(&state);
        let current = match state.take() {
            Some(Ok(bundle)) => bundle,
            _ => (self.load)(access).inspect_err(|e| *state = Some(Err(e.clone())))?,
        };

        let mut next = current.clone();
        change(&mut next);
        if next == current {
            *state = Some(Ok(current));
            return Ok(());
        }
        let result = (self.persist)(&next);
        *state = Some(Ok(if result.is_ok() { next } else { current }));
        result
    }

    /// Re-creates the item so the running build owns it: delete, then add the
    /// cached tokens again. The tokens stay in memory throughout, so a failed
    /// add (retried once) keeps them for this session and the next save writes
    /// the item again. Nothing to do without tokens: a later save creates the
    /// item under the running build anyway.
    pub(super) fn rebind(&self, remove: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        let state = locked(&self.state);
        let Some(Ok(bundle)) = state.as_ref() else {
            return Ok(());
        };
        if bundle.is_empty() {
            return Ok(());
        }
        remove()?;
        let result = (self.persist)(bundle).or_else(|_| (self.persist)(bundle));
        self.unsaved.store(result.is_err(), Ordering::Relaxed);
        result
    }

    fn write_back(&self, state: &Option<BundleRead>) {
        if let Some(Ok(bundle)) = state {
            if self.unsaved.load(Ordering::Relaxed) && (self.persist)(bundle).is_ok() {
                self.unsaved.store(false, Ordering::Relaxed);
            }
        }
    }

    /// Runs `change` with the state locked, so no read or save lands between
    /// its steps, and takes the bundle it returns as the current content. It
    /// gets the cached bundle, which is newer than a stored item that a failed
    /// rebind left missing. For moving the item to another backend.
    pub(super) fn switch(
        &self,
        change: impl FnOnce(Option<Bundle>) -> BundleRead,
    ) -> Result<(), String> {
        let mut state = locked(&self.state);
        let cached = state.as_ref().and_then(|read| read.as_ref().ok()).cloned();
        let bundle = change(cached)?;
        *state = Some(Ok(bundle));
        self.unsaved.store(false, Ordering::Relaxed);
        Ok(())
    }

    /// Keeps `error` as the outcome of the next reads, for tokens that exist
    /// but could not be reached (an old item that needs its dialog).
    pub(super) fn refuse(&self, error: &str) {
        *locked(&self.state) = Some(Err(error.to_string()));
    }

    /// Reads the item again with the dialog allowed and keeps the outcome,
    /// whatever it is. For the user's explicit "unlock" after a silent read
    /// was refused, or an earlier dialog was denied.
    pub(super) fn unlock(&self) -> Result<(), String> {
        let mut state = locked(&self.state);
        let loaded = (self.load)(Access::Interactive);
        let result = loaded.as_ref().map(|_| ()).map_err(Clone::clone);
        *state = Some(loaded);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn bundle(entries: &[(&str, &str, &str)]) -> Bundle {
        let mut bundle = Bundle::new();
        for (forge, account, token) in entries {
            set_token(&mut bundle, forge, account, token.to_string());
        }
        bundle
    }

    fn found(token: &str) -> TokenRead {
        Ok(Some(token.to_string()))
    }

    fn both_forges() -> BundleRead {
        Ok(bundle(&[
            ("github", "octocat@github.com", "ghp_abc"),
            ("gitlab", "me@gitlab.com", "glpat"),
        ]))
    }

    #[test]
    fn serialize_keys_tokens_by_forge_and_account() {
        let bundle = bundle(&[
            ("gitlab", "kmichalik@gitlab.example.com:8443", "glpat-xyz"),
            ("github", "octocat@github.com", "ghp_abc"),
        ]);

        let json = String::from_utf8(serialize(&bundle).unwrap()).unwrap();

        assert_eq!(
            json,
            r#"{"github":{"octocat@github.com":"ghp_abc"},"gitlab":{"kmichalik@gitlab.example.com:8443":"glpat-xyz"}}"#
        );
    }

    #[test]
    fn parse_reads_what_serialize_wrote() {
        let original = bundle(&[("github", "octocat@github.com", "ghp_abc")]);

        let parsed = parse(&serialize(&original).unwrap()).unwrap();

        assert_eq!(parsed, original);
    }

    #[test]
    fn parse_rejects_anything_but_the_bundle_shape() {
        assert!(parse(b"").is_err());
        assert!(parse(b"ghp_plain_token").is_err());
        assert!(parse(br#"["github"]"#).is_err());
        assert!(parse(br#"{"github":"ghp_abc"}"#).is_err());
    }

    #[test]
    fn parse_error_never_repeats_the_content() {
        let error = parse(br#"{"github":"ghp_secret_value"}"#).unwrap_err();

        assert!(!error.contains("ghp_secret_value"), "{error}");
    }

    #[test]
    fn set_token_replaces_an_existing_token_of_the_same_account() {
        let mut bundle = bundle(&[("github", "octocat@github.com", "old")]);

        set_token(&mut bundle, "github", "octocat@github.com", "new".into());

        assert_eq!(bundle["github"]["octocat@github.com"], "new");
    }

    #[test]
    fn set_token_if_absent_keeps_an_existing_token() {
        let mut bundle = bundle(&[("github", "octocat@github.com", "saved-later")]);

        set_token_if_absent(&mut bundle, "github", "octocat@github.com", "legacy".into());
        set_token_if_absent(&mut bundle, "gitlab", "me@gitlab.com", "legacy-gl".into());

        assert_eq!(bundle["github"]["octocat@github.com"], "saved-later");
        assert_eq!(bundle["gitlab"]["me@gitlab.com"], "legacy-gl");
    }

    #[test]
    fn remove_token_leaves_the_other_forge_and_drops_an_empty_forge() {
        let mut bundle = bundle(&[
            ("github", "octocat@github.com", "ghp_abc"),
            ("gitlab", "me@gitlab.com", "glpat"),
        ]);

        remove_token(&mut bundle, "github", "octocat@github.com");

        assert!(!bundle.contains_key("github"));
        assert_eq!(bundle["gitlab"]["me@gitlab.com"], "glpat");
    }

    #[test]
    fn get_reads_the_item_once_for_both_forges() {
        let reads = Cell::new(0);
        let store = TokenStore::new(
            |_| {
                reads.set(reads.get() + 1);
                both_forges()
            },
            |_| Ok(()),
        );

        assert_eq!(store.get("github", "octocat@github.com"), found("ghp_abc"));
        assert_eq!(store.get("gitlab", "me@gitlab.com"), found("glpat"));
        assert_eq!(store.get("github", "other@github.com"), Ok(None));
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn get_keeps_a_failed_read() {
        let reads = Cell::new(0);
        let store = TokenStore::new(
            |_| {
                reads.set(reads.get() + 1);
                Err("denied".to_string())
            },
            |_| Ok(()),
        );

        assert_eq!(store.get("github", "a"), Err("denied".to_string()));
        assert_eq!(store.get("gitlab", "b"), Err("denied".to_string()));
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn update_merges_into_the_stored_bundle_and_caches_the_result() {
        let reads = Cell::new(0);
        let saved = RefCell::new(None);
        let store = TokenStore::new(
            |_| {
                reads.set(reads.get() + 1);
                Ok(bundle(&[("gitlab", "me@gitlab.com", "glpat")]))
            },
            |bundle| {
                *saved.borrow_mut() = Some(bundle.clone());
                Ok(())
            },
        );

        let result = store.update(Access::Interactive, |bundle| {
            set_token(bundle, "github", "octocat@github.com", "ghp_abc".into())
        });

        assert_eq!(result, Ok(()));
        let saved = saved.take().unwrap();
        assert_eq!(saved["gitlab"]["me@gitlab.com"], "glpat");
        assert_eq!(saved["github"]["octocat@github.com"], "ghp_abc");
        assert_eq!(store.get("github", "octocat@github.com"), found("ghp_abc"));
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn update_keeps_the_cached_value_when_the_write_fails() {
        let fail = Cell::new(false);
        let store = TokenStore::new(
            |_| Ok(bundle(&[("github", "octocat@github.com", "old")])),
            |_| {
                if fail.get() {
                    Err("write failed".to_string())
                } else {
                    Ok(())
                }
            },
        );
        store.get("github", "octocat@github.com").unwrap();
        fail.set(true);

        let result = store.update(Access::Interactive, |bundle| {
            set_token(bundle, "github", "octocat@github.com", "new".into())
        });

        assert_eq!(result, Err("write failed".to_string()));
        assert_eq!(store.get("github", "octocat@github.com"), found("old"));
    }

    #[test]
    fn rebind_removes_the_item_then_writes_the_cached_tokens() {
        let log = RefCell::new(Vec::new());
        let store = TokenStore::new(
            |_| Ok(bundle(&[("github", "a", "ghp")])),
            |b| {
                log.borrow_mut().push(format!("add {}", b["github"]["a"]));
                Ok(())
            },
        );
        assert!(store.get("github", "a").is_ok());

        let result = store.rebind(|| {
            log.borrow_mut().push("remove".to_string());
            Ok(())
        });

        assert_eq!(result, Ok(()));
        assert_eq!(log.into_inner(), vec!["remove", "add ghp"]);
    }

    #[test]
    fn rebind_keeps_the_tokens_when_the_add_fails() {
        let adds = Cell::new(0);
        let store = TokenStore::new(
            |_| Ok(bundle(&[("github", "a", "ghp")])),
            |_| {
                adds.set(adds.get() + 1);
                Err("add failed".to_string())
            },
        );
        assert!(store.get("github", "a").is_ok());

        let result = store.rebind(|| Ok(()));

        assert_eq!(result, Err("add failed".to_string()));
        assert_eq!(adds.get(), 2);
        assert_eq!(store.get("github", "a"), found("ghp"));
    }

    #[test]
    fn a_failed_rebind_is_written_back_on_the_next_read() {
        let fail = Cell::new(true);
        let writes = Cell::new(0);
        let store = TokenStore::new(
            |_| Ok(bundle(&[("github", "a", "ghp")])),
            |_| {
                if fail.get() {
                    Err("add failed".to_string())
                } else {
                    writes.set(writes.get() + 1);
                    Ok(())
                }
            },
        );
        assert!(store.get("github", "a").is_ok());
        assert!(store.rebind(|| Ok(())).is_err());

        fail.set(false);
        assert_eq!(store.get("github", "a"), found("ghp"));
        assert_eq!(store.get("github", "a"), found("ghp"));

        assert_eq!(writes.get(), 1);
    }

    #[test]
    fn rebind_writes_nothing_when_the_removal_fails_or_there_is_nothing_to_move() {
        let store = TokenStore::new(
            |_| Ok(bundle(&[("github", "a", "ghp")])),
            |_| panic!("must not write"),
        );
        assert!(store.get("github", "a").is_ok());
        assert_eq!(
            store.rebind(|| Err("denied".to_string())),
            Err("denied".to_string())
        );

        let unloaded = TokenStore::new(|_| Ok(Bundle::new()), |_| panic!("must not write"));
        assert_eq!(unloaded.rebind(|| panic!("must not remove")), Ok(()));
        assert!(unloaded.get("github", "a").is_ok());
        assert_eq!(unloaded.rebind(|| panic!("must not remove")), Ok(()));
    }

    #[test]
    fn switch_takes_the_returned_bundle_and_clears_a_failure() {
        let store = TokenStore::new(|_| Err("denied".to_string()), |_| Ok(()));
        assert!(store.get("github", "a").is_err());

        let result = store.switch(|_| Ok(bundle(&[("github", "a", "ghp")])));

        assert_eq!(result, Ok(()));
        assert_eq!(store.get("github", "a"), found("ghp"));
    }

    #[test]
    fn switch_keeps_the_state_when_the_change_fails() {
        let store = TokenStore::new(|_| Ok(bundle(&[("github", "a", "ghp")])), |_| Ok(()));
        assert!(store.get("github", "a").is_ok());

        let result = store.switch(|_| Err("no".to_string()));

        assert_eq!(result, Err("no".to_string()));
        assert_eq!(store.get("github", "a"), found("ghp"));
    }

    #[test]
    fn refuse_makes_reads_fail_until_the_next_unlock() {
        let store = TokenStore::new(|_| Ok(Bundle::new()), |_| Ok(()));
        assert_eq!(store.get("github", "a"), Ok(None));

        store.refuse("keychain_locked");

        assert_eq!(store.get("github", "a"), Err("keychain_locked".to_string()));
        assert_eq!(store.unlock(), Ok(()));
        assert_eq!(store.get("github", "a"), Ok(None));
    }

    #[test]
    fn update_is_refused_while_the_item_cannot_be_read() {
        let persisted = Cell::new(false);
        let store = TokenStore::new(
            |_| Err("denied".to_string()),
            |_| {
                persisted.set(true);
                Ok(())
            },
        );

        let result = store.update(Access::Interactive, |bundle| {
            set_token(bundle, "github", "octocat@github.com", "ghp_abc".into())
        });

        assert_eq!(result, Err("denied".to_string()));
        assert!(!persisted.get());
    }

    #[test]
    fn update_retries_a_failed_read() {
        let reads = Cell::new(0);
        let store = TokenStore::new(
            |_| {
                reads.set(reads.get() + 1);
                if reads.get() == 1 {
                    Err("denied".to_string())
                } else {
                    Ok(Bundle::new())
                }
            },
            |_| Ok(()),
        );
        assert!(store.get("github", "a").is_err());

        let result = store.update(Access::Interactive, |bundle| {
            set_token(bundle, "github", "octocat@github.com", "ghp_abc".into())
        });

        assert_eq!(result, Ok(()));
        assert_eq!(store.get("github", "octocat@github.com"), found("ghp_abc"));
        assert_eq!(reads.get(), 2);
    }

    #[test]
    fn update_without_a_change_does_not_write() {
        let persisted = Cell::new(false);
        let store = TokenStore::new(
            |_| Ok(Bundle::new()),
            |_| {
                persisted.set(true);
                Ok(())
            },
        );

        let result = store.update(Access::Interactive, |bundle| {
            remove_token(bundle, "github", "octocat@github.com")
        });

        assert_eq!(result, Ok(()));
        assert!(!persisted.get());
    }

    #[test]
    fn get_reads_without_the_dialog_and_update_and_unlock_read_with_it() {
        let accesses = RefCell::new(Vec::new());
        let store = TokenStore::new(
            |access| {
                accesses.borrow_mut().push(access);
                Err("locked".to_string())
            },
            |_| Ok(()),
        );

        let _ = store.get("github", "a");
        let _ = store.update(Access::Interactive, |bundle| {
            set_token(bundle, "github", "a", "t".into())
        });
        let _ = store.unlock();

        assert_eq!(
            accesses.into_inner(),
            vec![Access::Silent, Access::Interactive, Access::Interactive]
        );
    }

    #[test]
    fn unlock_replaces_a_refused_read_with_the_tokens() {
        let store = TokenStore::new(
            |access| match access {
                Access::Silent => Err("locked".to_string()),
                Access::Interactive => both_forges(),
            },
            |_| Ok(()),
        );
        assert_eq!(
            store.get("github", "octocat@github.com"),
            Err("locked".to_string())
        );

        assert_eq!(store.unlock(), Ok(()));

        assert_eq!(store.get("github", "octocat@github.com"), found("ghp_abc"));
        assert_eq!(store.get("gitlab", "me@gitlab.com"), found("glpat"));
    }

    #[test]
    fn unlock_keeps_the_failure_when_the_dialog_is_denied() {
        let reads = Cell::new(0);
        let store = TokenStore::new(
            |_| {
                reads.set(reads.get() + 1);
                Err("denied".to_string())
            },
            |_| Ok(()),
        );

        assert_eq!(store.unlock(), Err("denied".to_string()));
        assert_eq!(store.get("github", "a"), Err("denied".to_string()));
        assert_eq!(reads.get(), 1);
    }
}
