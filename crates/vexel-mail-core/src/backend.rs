use std::path::Path;

use crate::error::{CoreError, Result};
use crate::i18n::tf;
use crate::mime::sanitize_filename;
use crate::model::{Folder, FolderRole};
use crate::store::MailStore;

/// Both Graph and MIME take the same address syntax from compose. A draft
/// with a half-typed address must stay local, so no field is silently dropped.
pub(crate) fn recipient_mailbox(
    address: &str,
    error_key: &str,
) -> Result<lettre::message::Mailbox> {
    address
        .trim()
        .parse::<lettre::message::Mailbox>()
        .map_err(|e| {
            CoreError::Backend(tf(error_key, &[("rcpt", address), ("err", &e.to_string())]))
        })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncSummary {
    pub fetched: usize,
    pub updated: usize,
    /// Fetched mails to tell the user about: unread, and in a folder where mail arrives.
    pub new_mail: usize,
}

/// Whether unread mail that turns up in such a folder is new to the user. Not what he wrote
/// himself, and neither junk nor what someone has put away.
pub fn mail_arrives_in(role: FolderRole) -> bool {
    matches!(role, FolderRole::Inbox | FolderRole::Custom)
}

/// Long IMAP folder names can push the UID beyond the file name limit.
/// Keep such messages apart even when their shortened names coincide.
pub(crate) fn attachment_dir_name(message_id: &str) -> String {
    let name = sanitize_filename(message_id);
    if name == message_id {
        return name;
    }
    format!("{name}:{}", attachment_digest(message_id.as_bytes()))
}

/// Distinguish files with the same name or truncated identifiers in the cache.
pub(crate) fn attachment_digest(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(data)[..12]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Keep same-named files apart without changing the name a forward or
/// continued draft takes from the path. Decrypted files use a private runtime
/// directory instead of the persistent attachment cache.
pub(crate) fn save_attachment(
    dir: &Path,
    idx: usize,
    filename: &str,
    data: &[u8],
) -> Option<String> {
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    let dir = dir.join(idx.to_string());
    let target = dir.join(sanitize_filename(filename));
    let write = || -> std::io::Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&target)?;
        file.write_all(data)
    };
    write().ok().map(|()| target.to_string_lossy().into_owned())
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
/// cached mails go with them, except drafts and sent mails that exist only here. Returns how
/// many were removed.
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
            if store.has_local_mails(&folder.id)? {
                let target = home_for_local_mails(&folder, listed);
                store.upsert_folder(&target)?;
                store.move_local_mails(&folder.id, &target.id)?;
            }
            store.delete_folder(&folder.id)?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Where the mails of `gone` that no server has go: the folder that now has its role, else
/// the local stand-in.
fn home_for_local_mails(gone: &Folder, listed: &[Folder]) -> Folder {
    let (role, suffix, name) = match gone.role {
        FolderRole::Sent => (FolderRole::Sent, "sent", "Sent"),
        _ => (FolderRole::Drafts, "drafts", "Drafts"),
    };
    listed
        .iter()
        .find(|f| f.role == role)
        .cloned()
        .unwrap_or_else(|| Folder {
            id: format!("{}-{suffix}", gone.account_id),
            account_id: gone.account_id.clone(),
            name: name.into(),
            remote_name: name.into(),
            role,
            unread_count: 0,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachments_keep_their_names_without_overwriting_other_files() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("vexel-files-{}", uuid::Uuid::new_v4()));
        let folder = "a".repeat(220);
        let dir = |uid| base.join(attachment_dir_name(&format!("a:a:{folder}:{uid}")));
        let one = save_attachment(&dir(1), 0, "plan.pdf", b"first").unwrap();
        let two = save_attachment(&dir(1), 1, "plan.pdf", b"second").unwrap();
        let three = save_attachment(&dir(2), 0, "../plan.pdf", b"third").unwrap();
        for (file, expected) in [(one, "first"), (two, "second"), (three, "third")] {
            assert_eq!(Path::new(&file).file_name().unwrap(), "plan.pdf");
            assert_eq!(fs::read_to_string(&file).unwrap(), expected);
            assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o077, 0);
        }
        fs::remove_dir_all(base).unwrap();
    }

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

    #[test]
    fn a_draft_that_exists_only_here_outlives_its_folder() {
        for successor in [true, false] {
            let store = MailStore::open_in_memory().unwrap();
            crate::fixtures::seed_mailbox(&store).unwrap();
            let folder = |id: &str, role| Folder {
                id: id.into(),
                account_id: "fx-imap".into(),
                name: id.into(),
                remote_name: id.into(),
                role,
                unread_count: 0,
            };
            let gone = folder("fx-imap:drafts", FolderRole::Drafts);
            store.upsert_folder(&gone).unwrap();
            let draft = crate::model::OutgoingDraft {
                account_id: "fx-imap".into(),
                subject: "Wichtig".into(),
                body_text: "Text".into(),
                ..Default::default()
            };
            let saved = store.record_local_draft(&draft).unwrap();
            // Whichever Drafts folder it went to: it lies in the one that goes.
            store.move_local_mails(&saved.folder_id, &gone.id).unwrap();
            let mut listed = vec![folder("fx-imap:inbox", FolderRole::Inbox)];
            if successor {
                listed.push(folder("fx-imap:entwuerfe", FolderRole::Drafts));
                store.upsert_folder(&listed[1]).unwrap();
            }
            assert!(prune_vanished_folders(&store, "fx-imap", &listed).unwrap() >= 1);
            let left = store.get_message(&saved.id).unwrap().unwrap();
            assert_eq!(
                left.folder_id,
                if successor {
                    "fx-imap:entwuerfe"
                } else {
                    "fx-imap-drafts"
                }
            );
            assert_eq!(left.body_text, "Text");
            assert!(store.saved_draft(&saved.id).unwrap().is_some());
        }
    }
}
