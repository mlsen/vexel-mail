use crate::error::Result;
use crate::model::{Folder, FolderRole};
use crate::store::MailStore;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncSummary {
    pub fetched: usize,
    pub updated: usize,
}

/// How many of the newest mails of a folder the regular sync keeps current.
pub fn sync_limit_for_role(role: FolderRole, max_per_folder: usize) -> usize {
    match role {
        FolderRole::Inbox => max_per_folder.max(10),
        FolderRole::Sent | FolderRole::Drafts => (max_per_folder / 2).clamp(10, 30),
        FolderRole::Archive | FolderRole::Trash => 15,
        FolderRole::Custom => (max_per_folder / 2).clamp(10, 25),
        FolderRole::Spam => 15,
    }
}

/// Removes the cached server folders of `account_id` that are not among `listed` (the
/// server's complete folder list): they were deleted or renamed in another client. Their
/// cached mails go with them. Returns how many were removed.
///
/// Server folders have ids of the form `<account>:…`; the local stand-ins for Sent and Drafts
/// (`<account>-sent`, created when a mail could only be kept locally) are not touched.
pub(crate) fn prune_vanished_folders(
    store: &MailStore,
    account_id: &str,
    listed: &[Folder],
) -> Result<usize> {
    // An empty list is a server hiccup, not a mailbox without folders.
    if listed.is_empty() {
        return Ok(0);
    }
    let prefix = format!("{account_id}:");
    let mut removed = 0;
    for folder in store.list_folders()? {
        if folder.account_id == account_id
            && folder.id.starts_with(&prefix)
            && !listed.iter().any(|f| f.id == folder.id)
        {
            store.delete_folder(&folder.id)?;
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_gone_on_the_server_are_dropped_with_their_mails() {
        let store = MailStore::open_in_memory().unwrap();
        crate::fixtures::seed_mailbox(&store).unwrap();
        let folder = |id: &str, account: &str| Folder {
            id: id.into(),
            account_id: account.into(),
            name: id.into(),
            remote_name: id.into(),
            role: FolderRole::Custom,
            unread_count: 0,
        };
        let kept = folder("fx-imap:rechnungen", "fx-imap");
        let gone = folder("fx-imap:alt", "fx-imap");
        let other_account = folder("fx-m365:gf-1", "fx-m365");
        for f in [&kept, &gone, &other_account] {
            store.upsert_folder(f).unwrap();
        }
        let mut msg = store.get_message("msg-2").unwrap().unwrap();
        msg.id = "fx-imap:alt:7".into();
        msg.folder_id = gone.id.clone();
        store.upsert_message(&msg).unwrap();

        let ids = |store: &MailStore| -> Vec<String> {
            store
                .list_folders()
                .unwrap()
                .into_iter()
                .map(|f| f.id)
                .collect()
        };
        // Nothing listed: nothing is concluded from that.
        assert_eq!(prune_vanished_folders(&store, "fx-imap", &[]).unwrap(), 0);
        assert!(ids(&store).contains(&gone.id));

        let listed = [kept.clone()];
        assert_eq!(
            prune_vanished_folders(&store, "fx-imap", &listed).unwrap(),
            1
        );
        let left = ids(&store);
        assert!(!left.contains(&gone.id));
        assert!(store.get_message("fx-imap:alt:7").unwrap().is_none());
        assert!(left.contains(&kept.id));
        assert!(left.contains(&other_account.id), "other accounts stay");
        // The fixture's folders have no `<account>:` id, like the local Sent/Drafts stand-ins.
        assert!(left.contains(&"fx-imap-sent".to_string()));
        assert!(store.get_message("msg-2").unwrap().is_some());
    }
}
