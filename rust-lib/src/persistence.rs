//! On-disk persistence for chat module state (`history.json`).
//!
//! ## File
//!
//! Lives at `history.json` inside the instance persistence path the host
//! assigns (`RustModuleContext::instance_persistence_path`). Format is the
//! pretty-printed JSON serialisation of [`AppState`].
//!
//! ## Write triggers
//!
//! [`save_state`] is invoked after every mutation that should survive a
//! restart:
//! - C ABI calls that mutate state (create_conversation, send_message,
//!   set_installation_name, set_conversation_nickname, delete_conversation).
//! - Inbound `messageReceived` handling that lands a decrypted message in
//!   the history.
//! - The final write at `peers_core_shutdown`.
//!
//! ## Atomicity
//!
//! Writes go to `history.json.tmp` first, then POSIX `rename` over the
//! target. `rename` is atomic on the same filesystem, so a crash mid-write
//! leaves the prior `history.json` intact rather than truncated.
//!
//! ## Recovery
//!
//! [`load_state`] returns `AppState::default()` on a missing, unreadable,
//! or unparseable file and logs to stderr. An unparseable file is renamed
//! to `history.json.bad.<ts>` so the next save doesn't overwrite it.
//!
//! ## Privacy
//!
//! `history.json` is plaintext on disk. Conversation messages, nicknames,
//! and the installation-name override are all stored unencrypted. Only the
//! libchat identity material in `identity.db` (sibling file) is protected
//! by sqlcipher. Any future change to what's persisted here should weigh
//! that caveat.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// A single rendered message in a conversation's local history view.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DisplayMessage {
    /// `true` if this installation produced the message; `false` for inbound.
    pub from_self: bool,
    /// UTF-8 message body as the user typed (or as decrypted).
    pub content: String,
    /// Milliseconds since the Unix epoch when the message was recorded
    /// locally — not authoritative across peers.
    pub timestamp_ms: u64,
    /// Sender's account address (device id if unassociated); `None` on
    /// messages this installation sent.
    pub sender: Option<String>,
}

/// Whether a conversation is pairwise or a group; drives the members-panel
/// affordance in the UI. Serialised as the contract's `"direct"`/`"group"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ConversationKind {
    #[default]
    Direct,
    Group,
}

impl ConversationKind {
    /// The contract wire string (`"direct"` / `"group"`).
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ConversationKind::Direct => "direct",
            ConversationKind::Group => "group",
        }
    }
}

/// Per-conversation state held alongside libchat's cryptographic state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ChatSession {
    /// libchat conversation ID.
    pub chat_id: String,
    /// User-set display label. `None` falls back to `module::short_label`.
    pub nickname: Option<String>,
    /// Pairwise vs group. `#[serde(default)]` reads pre-kind history as direct.
    #[serde(default)]
    pub kind: ConversationKind,
    /// Group's shared name, `None` for a direct conversation or unnamed group.
    #[serde(default)]
    pub name: Option<String>,
    /// Group's shared description, `None` when unset.
    #[serde(default)]
    pub description: Option<String>,
    /// Append-only render log of messages exchanged in this conversation.
    pub messages: Vec<DisplayMessage>,
}

/// Top-level persisted document. `#[serde(default)]` keeps additive
/// schema changes safe — missing fields default rather than failing
/// the parse.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct AppState {
    pub chats: HashMap<String, ChatSession>,
    /// User-overridden installation name. `None` falls back to
    /// `ChatClient::installation_name()`. Superseded once Accounts land.
    pub installation_name: Option<String>,
    /// Locally-deleted convo IDs. Inbound messages for these are
    /// dropped — libchat retains the crypto state regardless.
    pub deleted: HashSet<String>,
}

/// Drop display sessions whose cryptographic state libchat cannot reload.
/// DirectV1 delegates to persisted GroupV1 state and is restart-safe at the
/// pinned libchat revision. GroupV2 remains explicitly non-reloadable upstream,
/// so retaining those rows would present a dead conversation as usable.
pub(crate) fn discard_non_reloadable_sessions(state: &mut AppState, has_crypto_store: bool) {
    if !has_crypto_store {
        state.chats.clear();
        return;
    }
    state
        .chats
        .retain(|_, session| session.kind == ConversationKind::Direct);
}

pub(crate) fn load_restart_state(
    path: &Path,
    has_crypto_store: bool,
) -> io::Result<(AppState, bool)> {
    let mut state = load_state(path);
    let mut archived = false;
    let mut backup_path = None;
    if !has_crypto_store && !state.chats.is_empty() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let backup = path.with_file_name(format!(
            "history.pre-persistence.{}.{stamp}.json",
            std::process::id()
        ));
        fs::hard_link(path, &backup)?;
        fs::remove_file(path)?;
        #[cfg(unix)]
        if let Some(parent) = path.parent() {
            fs::File::open(parent)?.sync_all()?;
        }
        archived = true;
        backup_path = Some(backup);
    }
    discard_non_reloadable_sessions(&mut state, has_crypto_store);
    if archived {
        if let Err(save_error) = save_state(&state, path) {
            let backup = backup_path
                .as_ref()
                .ok_or_else(|| io::Error::other("archived migration state has no backup path"))?;
            fs::hard_link(backup, path).map_err(|restore_error| {
                io::Error::other(format!(
                    "save sanitized migration state failed ({save_error}); restoring original failed ({restore_error})"
                ))
            })?;
            #[cfg(unix)]
            if let Some(parent) = path.parent() {
                fs::File::open(parent)?.sync_all()?;
            }
            return Err(save_error);
        }
    }
    Ok((state, archived))
}

pub(crate) fn load_state(path: &Path) -> AppState {
    if !path.exists() {
        return AppState::default();
    }

    let contents = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                "load_state: cannot read {}: {e}; starting with default state",
                path.display()
            );
            return AppState::default();
        }
    };

    match serde_json::from_str::<AppState>(&contents) {
        Ok(s) => s,
        Err(e) => {
            // Move the unparseable file aside so the next save doesn't
            // overwrite it.
            let suffix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let bad = path.with_extension(format!("json.bad.{suffix}"));
            if let Err(rename_err) = fs::rename(path, &bad) {
                tracing::error!(
                    "load_state: parse failure on {}: {e}; \
                     ALSO failed to move corrupt file aside ({rename_err}); \
                     starting with default state, and the next save overwrites it",
                    path.display()
                );
            } else {
                tracing::warn!(
                    "load_state: parse failure on {}: {e}; \
                     corrupt file moved to {}; starting with default state",
                    path.display(),
                    bad.display()
                );
            }
            AppState::default()
        }
    }
}

/// Persist `state` to `path`. Returns the underlying I/O (or serialisation)
/// error so callers can surface a failed write rather than silently report
/// success — a mutation whose `save_state` fails would otherwise vanish on the
/// next `load_state`.
pub(crate) fn save_state(state: &AppState, path: &Path) -> io::Result<()> {
    let json = serde_json::to_string_pretty(state).map_err(io::Error::other)?;
    // tmp-file + rename gives POSIX-atomic replacement on the same
    // filesystem; a crash mid-write leaves the prior file intact.
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json).and_then(|_| fs::rename(&tmp, path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fresh_tmp(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "rust-peers-core-test-{}-{}-{}",
            name,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn load_state_returns_default_when_missing() {
        let dir = fresh_tmp("missing");
        let p = dir.join("history.json");
        let s = load_state(&p);
        assert!(s.chats.is_empty());
        assert_eq!(s.installation_name, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_state_tolerates_missing_fields() {
        let dir = fresh_tmp("missing_field");
        let p = dir.join("history.json");
        let raw = r#"{"chats":{"abc":{"chat_id":"abc","nickname":null,"messages":[]}}}"#;
        fs::write(&p, raw).unwrap();
        let s = load_state(&p);
        assert_eq!(s.chats.len(), 1);
        assert!(s.chats.contains_key("abc"));
        // A pre-kind record defaults to direct rather than failing the parse.
        assert_eq!(s.chats["abc"].kind, ConversationKind::Direct);
        // A pre-metadata record defaults its name and description to unset.
        assert_eq!(s.chats["abc"].name, None);
        assert_eq!(s.chats["abc"].description, None);
        assert_eq!(s.installation_name, None);
        assert!(s.deleted.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_state_moves_corrupt_file_aside() {
        let dir = fresh_tmp("corrupt");
        let p = dir.join("history.json");
        fs::write(&p, "not valid json {{{").unwrap();
        let s = load_state(&p);
        assert!(s.chats.is_empty());
        // Original file is gone — it was renamed, not silently deleted.
        assert!(!p.exists());
        let renamed = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .find(|e| e.file_name().to_string_lossy().contains(".bad."))
            .expect("expected a .bad.<ts> file");
        let preserved = fs::read_to_string(renamed.path()).unwrap();
        assert!(preserved.contains("not valid json"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_state_reports_write_failure() {
        // Parent directory does not exist, so the tmp write fails — save_state
        // must surface it, not swallow it.
        let p = std::env::temp_dir()
            .join("rust-peers-core-test-no-such-dir-xyz")
            .join("history.json");
        let _ = fs::remove_dir_all(p.parent().unwrap());
        assert!(save_state(&AppState::default(), &p).is_err());
    }

    #[test]
    fn deleted_set_survives_round_trip() {
        let dir = fresh_tmp("deleted");
        let p = dir.join("history.json");
        let mut s = AppState::default();
        s.deleted.insert("abc".into());
        s.deleted.insert("xyz".into());
        save_state(&s, &p).unwrap();
        let loaded = load_state(&p);
        assert!(loaded.deleted.contains("abc"));
        assert!(loaded.deleted.contains("xyz"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restart_state_keeps_direct_sessions_and_discards_non_reloadable_groups() {
        let mut state = AppState::default();
        state.chats.insert(
            "direct".into(),
            ChatSession {
                chat_id: "direct".into(),
                nickname: Some("peer".into()),
                kind: ConversationKind::Direct,
                name: None,
                description: None,
                messages: vec![DisplayMessage {
                    from_self: true,
                    content: "survives".into(),
                    timestamp_ms: 1,
                    sender: None,
                }],
            },
        );
        state.chats.insert(
            "group".into(),
            ChatSession {
                chat_id: "group".into(),
                nickname: None,
                kind: ConversationKind::Group,
                name: Some("not reloadable".into()),
                description: None,
                messages: Vec::new(),
            },
        );

        discard_non_reloadable_sessions(&mut state, true);

        assert!(state.chats.contains_key("direct"));
        assert_eq!(state.chats["direct"].messages[0].content, "survives");
        assert!(!state.chats.contains_key("group"));
    }

    #[test]
    fn pre_persistence_history_is_not_presented_as_live_without_crypto_state() {
        let mut state = AppState {
            installation_name: Some("kept".into()),
            ..AppState::default()
        };
        state.chats.insert(
            "old-direct".into(),
            ChatSession {
                chat_id: "old-direct".into(),
                nickname: None,
                kind: ConversationKind::Direct,
                name: None,
                description: None,
                messages: Vec::new(),
            },
        );

        discard_non_reloadable_sessions(&mut state, false);

        assert!(state.chats.is_empty());
        assert_eq!(state.installation_name.as_deref(), Some("kept"));
    }

    #[test]
    fn pre_persistence_history_is_archived_verbatim() {
        let dir = fresh_tmp("pre-persistence");
        let path = dir.join("history.json");
        let mut state = AppState {
            installation_name: Some("kept".into()),
            ..AppState::default()
        };
        state.chats.insert(
            "old-direct".into(),
            ChatSession {
                chat_id: "old-direct".into(),
                nickname: None,
                kind: ConversationKind::Direct,
                name: None,
                description: None,
                messages: Vec::new(),
            },
        );
        save_state(&state, &path).unwrap();
        let original = fs::read(&path).unwrap();

        let (loaded, archived) = load_restart_state(&path, false).unwrap();

        assert!(archived);
        assert!(loaded.chats.is_empty());
        assert_eq!(loaded.installation_name.as_deref(), Some("kept"));
        assert!(path.exists());
        let sanitized = load_state(&path);
        assert!(sanitized.chats.is_empty());
        assert_eq!(sanitized.installation_name.as_deref(), Some("kept"));
        let backups: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("history.pre-persistence.")
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read(backups[0].path()).unwrap(), original);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_state_round_trips() {
        let dir = fresh_tmp("rt");
        let p = dir.join("history.json");
        let mut s = AppState {
            installation_name: Some("alice".into()),
            ..AppState::default()
        };
        s.chats.insert(
            "convo".into(),
            ChatSession {
                chat_id: "convo".into(),
                nickname: Some("bob".into()),
                kind: ConversationKind::Group,
                name: Some("Book Club".into()),
                description: Some("Weekly reads".into()),
                messages: vec![DisplayMessage {
                    from_self: true,
                    content: "hi".into(),
                    timestamp_ms: 42,
                    sender: None,
                }],
            },
        );
        save_state(&s, &p).unwrap();

        let loaded = load_state(&p);
        assert_eq!(loaded.installation_name.as_deref(), Some("alice"));
        assert_eq!(loaded.chats.len(), 1);
        let convo = &loaded.chats["convo"];
        assert_eq!(convo.nickname.as_deref(), Some("bob"));
        assert_eq!(convo.kind, ConversationKind::Group);
        assert_eq!(convo.name.as_deref(), Some("Book Club"));
        assert_eq!(convo.description.as_deref(), Some("Weekly reads"));
        assert_eq!(convo.messages.len(), 1);
        assert_eq!(convo.messages[0].content, "hi");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn conversation_kind_uses_contract_strings() {
        assert_eq!(ConversationKind::Direct.as_str(), "direct");
        assert_eq!(ConversationKind::Group.as_str(), "group");
        // serde emits the same wire form `as_str` returns.
        assert_eq!(
            serde_json::to_value(ConversationKind::Group).unwrap(),
            serde_json::json!("group")
        );
        assert_eq!(
            serde_json::from_value::<ConversationKind>(serde_json::json!("direct")).unwrap(),
            ConversationKind::Direct
        );
    }
}
