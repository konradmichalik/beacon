use serde_json::Value;

/// A token stored by an earlier version: one Keychain item per forge.
#[derive(Debug, PartialEq)]
pub(super) struct LegacyItem {
    pub(super) forge: &'static str,
    pub(super) service: &'static str,
    pub(super) account: String,
}

/// The items a configured connection may still have under the old layout. The
/// account comes from the `keychainAccount` the config already carries.
pub(super) fn items(
    github_config: Option<&Value>,
    gitlab_config: Option<&Value>,
) -> Vec<LegacyItem> {
    [
        ("github", "com.beacon.notifications.github", github_config),
        ("gitlab", "com.beacon.notifications.gitlab", gitlab_config),
    ]
    .into_iter()
    .filter_map(|(forge, service, config)| {
        let account = config?.get("keychainAccount")?.as_str()?;
        (!account.is_empty()).then(|| LegacyItem {
            forge,
            service,
            account: account.to_string(),
        })
    })
    .collect()
}

/// Moves the tokens of `items` into the combined item. Each item is handled on
/// its own: one that `read` could not deliver (a denied dialog) is skipped and
/// stays for the next launch, the others still move. The old items are deleted
/// only after `save` succeeded, so a failed write leaves all of them in place.
/// Returns the number of migrated tokens.
pub(super) fn migrate(
    items: &[LegacyItem],
    read: impl Fn(&LegacyItem) -> Option<String>,
    save: impl FnOnce(&[(&LegacyItem, String)]) -> Result<(), String>,
    delete: impl Fn(&LegacyItem),
) -> Result<usize, String> {
    let found: Vec<_> = items
        .iter()
        .filter_map(|item| Some((item, read(item)?)))
        .collect();
    if found.is_empty() {
        return Ok(0);
    }

    save(&found)?;
    for (item, _) in &found {
        delete(item);
    }
    Ok(found.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;

    fn item(forge: &'static str, service: &'static str, account: &str) -> LegacyItem {
        LegacyItem {
            forge,
            service,
            account: account.to_string(),
        }
    }

    fn two_items() -> Vec<LegacyItem> {
        vec![
            item(
                "github",
                "com.beacon.notifications.github",
                "octocat@github.com",
            ),
            item("gitlab", "com.beacon.notifications.gitlab", "me@gitlab.com"),
        ]
    }

    #[test]
    fn items_come_from_the_keychain_account_of_each_config() {
        let github = json!({ "username": "octocat", "keychainAccount": "octocat@github.com" });
        let gitlab = json!({ "keychainAccount": "me@gitlab.example.com:8443" });

        assert_eq!(
            items(Some(&github), Some(&gitlab)),
            vec![
                item(
                    "github",
                    "com.beacon.notifications.github",
                    "octocat@github.com"
                ),
                item(
                    "gitlab",
                    "com.beacon.notifications.gitlab",
                    "me@gitlab.example.com:8443"
                ),
            ]
        );
    }

    #[test]
    fn items_skip_configs_without_a_usable_account() {
        let no_account = json!({ "username": "octocat" });
        let empty_account = json!({ "keychainAccount": "" });
        let wrong_type = json!({ "keychainAccount": 5 });

        assert!(items(Some(&no_account), Some(&empty_account)).is_empty());
        assert!(items(Some(&wrong_type), None).is_empty());
        assert!(items(None, None).is_empty());
    }

    #[test]
    fn migrate_saves_every_token_then_deletes_the_old_items() {
        let items = two_items();
        let saved = RefCell::new(Vec::new());
        let deleted = RefCell::new(Vec::new());

        let count = migrate(
            &items,
            |item| Some(format!("token-of-{}", item.forge)),
            |tokens| {
                *saved.borrow_mut() = tokens
                    .iter()
                    .map(|(item, token)| (item.forge, item.account.clone(), token.clone()))
                    .collect();
                Ok(())
            },
            |item| deleted.borrow_mut().push(item.service),
        );

        assert_eq!(count, Ok(2));
        assert_eq!(
            saved.into_inner(),
            vec![
                (
                    "github",
                    "octocat@github.com".to_string(),
                    "token-of-github".to_string()
                ),
                (
                    "gitlab",
                    "me@gitlab.com".to_string(),
                    "token-of-gitlab".to_string()
                ),
            ]
        );
        assert_eq!(
            deleted.into_inner(),
            vec![
                "com.beacon.notifications.github",
                "com.beacon.notifications.gitlab"
            ]
        );
    }

    #[test]
    fn migrate_keeps_the_old_items_when_the_write_fails() {
        let items = two_items();
        let deleted = RefCell::new(0);

        let result = migrate(
            &items,
            |_| Some("token".to_string()),
            |_| Err("write failed".to_string()),
            |_| *deleted.borrow_mut() += 1,
        );

        assert_eq!(result, Err("write failed".to_string()));
        assert_eq!(deleted.into_inner(), 0);
    }

    #[test]
    fn migrate_moves_the_readable_items_and_leaves_the_others() {
        let items = two_items();
        let saved = RefCell::new(Vec::new());
        let deleted = RefCell::new(Vec::new());

        let count = migrate(
            &items,
            |item| (item.forge == "gitlab").then(|| "glpat".to_string()),
            |tokens| {
                saved
                    .borrow_mut()
                    .extend(tokens.iter().map(|(item, _)| item.forge));
                Ok(())
            },
            |item| deleted.borrow_mut().push(item.forge),
        );

        assert_eq!(count, Ok(1));
        assert_eq!(saved.into_inner(), vec!["gitlab"]);
        assert_eq!(deleted.into_inner(), vec!["gitlab"]);
    }

    #[test]
    fn migrate_does_nothing_without_tokens() {
        let items = two_items();

        let count = migrate(
            &items,
            |_| None,
            |_| panic!("must not write"),
            |_| panic!("must not delete"),
        );

        assert_eq!(count, Ok(0));
    }
}
