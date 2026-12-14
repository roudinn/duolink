//! Local SQLite persistence for P2P direct messages, groups, attachments, and unread state.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::friends;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Group {
    pub id: String,
    pub name: String,
    #[serde(skip)]
    pub key: [u8; 32],
    /// Base64url-encoded 32-byte public keys of all members (including self).
    pub members: Vec<String>,
    pub created_at: u64,
}

impl Group {
    pub fn chat_id(&self) -> String {
        group_chat_id(&self.id)
    }

    pub fn key_b64(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.key)
    }

    pub fn member_keys(&self) -> Vec<[u8; 32]> {
        self.members
            .iter()
            .filter_map(|m| URL_SAFE_NO_PAD.decode(m).ok()?.try_into().ok())
            .collect()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReactionGroup {
    pub emoji: String,
    pub count: usize,
    pub me: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessage {
    pub id: String,
    pub chat_id: String,
    /// Short hex ID (`friends::short_id`) of sender.
    pub sender: String,
    pub sender_name: String,
    pub ts: u64,
    /// `"text"`, `"invite"`, `"call"`, `"file"`, `"image"`, `"system"`.
    pub kind: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default)]
    pub edited: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<ReactionGroup>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSummary {
    pub chat_id: String,
    pub last_ts: u64,
    pub last_preview: String,
    pub unread: u32,
}

pub fn dm_chat_id(peer: &[u8; 32]) -> String {
    format!("dm:{}", friends::short_id(peer))
}

pub fn group_chat_id(group_id: &str) -> String {
    format!("grp:{group_id}")
}

pub fn server_channel_chat_id(server_id: &str, channel_id: &str) -> String {
    format!("srv:{server_id}:{channel_id}")
}

pub fn parse_server_chat_id(chat_id: &str) -> Option<(&str, &str)> {
    let rest = chat_id.strip_prefix("srv:")?;
    let (sid, cid) = rest.split_once(':')?;
    if sid.is_empty() || cid.is_empty() || cid.contains(':') {
        return None;
    }
    Some((sid, cid))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ServerChannel {
    pub id: String,
    pub name: String,
    /// `"text"` or `"voice"`.
    pub kind: String,
    pub position: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ServerMember {
    /// Base64url-encoded 32-byte public key.
    pub pubkey: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Server {
    pub id: String,
    pub name: String,
    /// Base64url-encoded 32-byte public key of the server owner.
    pub owner: String,
    #[serde(skip)]
    pub key: [u8; 32],
    pub rev: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_b64: Option<String>,
    pub channels: Vec<ServerChannel>,
    pub members: Vec<ServerMember>,
    pub created_at: u64,
}

impl Server {
    pub fn key_b64(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.key)
    }

    pub fn owner_key(&self) -> Option<[u8; 32]> {
        URL_SAFE_NO_PAD.decode(&self.owner).ok()?.try_into().ok()
    }

    pub fn member_keys(&self) -> Vec<[u8; 32]> {
        self.members
            .iter()
            .filter_map(|m| URL_SAFE_NO_PAD.decode(&m.pubkey).ok()?.try_into().ok())
            .collect()
    }

    pub fn has_channel(&self, channel_id: &str) -> bool {
        self.channels.iter().any(|c| c.id == channel_id)
    }

    pub fn channel(&self, channel_id: &str) -> Option<&ServerChannel> {
        self.channels.iter().find(|c| c.id == channel_id)
    }
}

pub struct ChatStore {
    db: Connection,
    attachments_dir: PathBuf,
}

impl ChatStore {
    pub fn open(data: &Path) -> Result<Self> {
        let attachments_dir = data.join("attachments");
        fs::create_dir_all(&attachments_dir)?;
        let db = Connection::open(data.join("chat.db"))?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 3000;
             CREATE TABLE IF NOT EXISTS groups (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 key BLOB NOT NULL,
                 created_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS group_members (
                 group_id TEXT NOT NULL,
                 pubkey TEXT NOT NULL,
                 PRIMARY KEY (group_id, pubkey)
             );
             CREATE TABLE IF NOT EXISTS messages (
                 id TEXT PRIMARY KEY,
                 chat_id TEXT NOT NULL,
                 sender TEXT NOT NULL,
                 sender_name TEXT NOT NULL,
                 ts INTEGER NOT NULL,
                 kind TEXT NOT NULL,
                 body TEXT NOT NULL,
                 meta TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_messages_chat_ts ON messages(chat_id, ts, id);
             CREATE TABLE IF NOT EXISTS read_state (
                 chat_id TEXT PRIMARY KEY,
                 last_read_ts INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS reactions (
                 msg_id TEXT NOT NULL,
                 sender TEXT NOT NULL,
                 emoji TEXT NOT NULL,
                 PRIMARY KEY (msg_id, sender, emoji)
             );
             CREATE TABLE IF NOT EXISTS servers (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 owner TEXT NOT NULL,
                 key BLOB NOT NULL,
                 rev INTEGER NOT NULL DEFAULT 1,
                 icon_b64 TEXT,
                 created_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS server_channels (
                 server_id TEXT NOT NULL,
                 id TEXT NOT NULL,
                 name TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 position INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (server_id, id)
             );
             CREATE TABLE IF NOT EXISTS server_members (
                 server_id TEXT NOT NULL,
                 pubkey TEXT NOT NULL,
                 name TEXT NOT NULL DEFAULT '',
                 PRIMARY KEY (server_id, pubkey)
             );",
        )?;
        // Safe idempotent migrations for existing chat.db files.
        let _ = db.execute("ALTER TABLE messages ADD COLUMN reply_to TEXT", []);
        let _ = db.execute("ALTER TABLE messages ADD COLUMN edited INTEGER NOT NULL DEFAULT 0", []);
        Ok(Self { db, attachments_dir })
    }

    pub fn attachments_dir(&self) -> &Path {
        &self.attachments_dir
    }

    pub fn upsert_group(&self, group: &Group) -> Result<()> {
        self.db.execute(
            "INSERT INTO groups (id, name, key, created_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name",
            params![group.id, group.name, group.key.as_slice(), group.created_at as i64],
        )?;
        for member in &group.members {
            self.db.execute(
                "INSERT OR IGNORE INTO group_members (group_id, pubkey) VALUES (?1, ?2)",
                params![group.id, member],
            )?;
        }
        Ok(())
    }

    pub fn remove_group_member(&self, group_id: &str, pubkey_b64: &str) -> Result<()> {
        self.db.execute(
            "DELETE FROM group_members WHERE group_id = ?1 AND pubkey = ?2",
            params![group_id, pubkey_b64],
        )?;
        Ok(())
    }

    fn remove_attachment_from_meta(&self, meta: Option<&str>) {
        let Some(meta_str) = meta else { return };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(meta_str) else {
            return;
        };
        let Some(file) = val.get("file").and_then(|v| v.as_str()) else {
            return;
        };
        if !file.is_empty()
            && !file.contains("..")
            && file
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            let _ = fs::remove_file(self.attachments_dir.join(file));
        }
    }

    pub fn delete_group(&self, group_id: &str) -> Result<()> {
        let chat_id = format!("grp:{group_id}");
        let metas: Vec<String> = self
            .db
            .prepare("SELECT meta FROM messages WHERE chat_id = ?1 AND meta IS NOT NULL")
            .ok()
            .map(|mut stmt| {
                stmt.query_map([&chat_id], |row| row.get::<_, String>(0))
                    .ok()
                    .into_iter()
                    .flatten()
                    .flatten()
                    .collect()
            })
            .unwrap_or_default();
        self.db.execute_batch("BEGIN IMMEDIATE;")?;
        let res = (|| -> Result<()> {
            self.db.execute(
                "DELETE FROM reactions WHERE msg_id IN (SELECT id FROM messages WHERE chat_id = ?1)",
                [&chat_id],
            )?;
            self.db.execute("DELETE FROM messages WHERE chat_id = ?1", [&chat_id])?;
            self.db.execute("DELETE FROM read_state WHERE chat_id = ?1", [&chat_id])?;
            self.db.execute("DELETE FROM group_members WHERE group_id = ?1", [group_id])?;
            self.db.execute("DELETE FROM groups WHERE id = ?1", [group_id])?;
            Ok(())
        })();
        if res.is_ok() {
            self.db.execute_batch("COMMIT;")?;
            for meta in metas {
                self.remove_attachment_from_meta(Some(&meta));
            }
        } else {
            let _ = self.db.execute_batch("ROLLBACK;");
        }
        res
    }

    pub fn groups(&self) -> Vec<Group> {
        let Ok(mut stmt) = self
            .db
            .prepare("SELECT id, name, key, created_at FROM groups ORDER BY created_at DESC")
        else {
            return Vec::new();
        };
        let rows = stmt
            .query_map([], |row| {
                let id: String = row.get(0)?;
                let name: String = row.get(1)?;
                let key_vec: Vec<u8> = row.get(2)?;
                let created_at: i64 = row.get(3)?;
                Ok((id, name, key_vec, created_at))
            })
            .ok();
        let mut out = Vec::new();
        if let Some(rows) = rows {
            for row in rows.flatten() {
                let Ok(key) = <[u8; 32]>::try_from(row.2.as_slice()) else {
                    continue;
                };
                let members = self.group_members(&row.0);
                out.push(Group {
                    id: row.0,
                    name: row.1,
                    key,
                    members,
                    created_at: row.3.max(0) as u64,
                });
            }
        }
        out
    }

    pub fn group(&self, group_id: &str) -> Option<Group> {
        let mut stmt = self
            .db
            .prepare("SELECT id, name, key, created_at FROM groups WHERE id = ?1")
            .ok()?;
        let row = stmt
            .query_row([group_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .ok()?;
        let key: [u8; 32] = row.2.as_slice().try_into().ok()?;
        let members = self.group_members(&row.0);
        Some(Group {
            id: row.0,
            name: row.1,
            key,
            members,
            created_at: row.3.max(0) as u64,
        })
    }

    fn group_members(&self, group_id: &str) -> Vec<String> {
        let Ok(mut stmt) = self
            .db
            .prepare("SELECT pubkey FROM group_members WHERE group_id = ?1 ORDER BY pubkey")
        else {
            return Vec::new();
        };
        stmt.query_map([group_id], |row| row.get::<_, String>(0))
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .collect()
    }

    pub fn upsert_server(&self, server: &Server) -> Result<()> {
        let existing_rev: Option<u64> = self
            .db
            .query_row(
                "SELECT rev FROM servers WHERE id = ?1",
                [&server.id],
                |row| row.get::<_, i64>(0),
            )
            .ok()
            .map(|r| r.max(0) as u64);
        let replace_structure = existing_rev.is_none_or(|r| server.rev >= r);
        self.db.execute_batch("BEGIN IMMEDIATE;")?;
        let res = (|| -> Result<()> {
            if replace_structure {
                self.db.execute(
                    "INSERT INTO servers (id, name, owner, key, rev, icon_b64, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(id) DO UPDATE SET
                       name = excluded.name,
                       rev = excluded.rev,
                       icon_b64 = COALESCE(excluded.icon_b64, servers.icon_b64)",
                    params![
                        server.id,
                        server.name,
                        server.owner,
                        server.key.as_slice(),
                        server.rev as i64,
                        server.icon_b64,
                        server.created_at as i64
                    ],
                )?;
                if !server.channels.is_empty() {
                    self.db.execute(
                        "DELETE FROM server_channels WHERE server_id = ?1",
                        [&server.id],
                    )?;
                    for ch in &server.channels {
                        self.db.execute(
                            "INSERT OR REPLACE INTO server_channels (server_id, id, name, kind, position)
                             VALUES (?1, ?2, ?3, ?4, ?5)",
                            params![server.id, ch.id, ch.name, ch.kind, ch.position],
                        )?;
                    }
                }
                if existing_rev.is_some_and(|r| server.rev > r) && !server.members.is_empty() {
                    // Authoritative newer revision from owner replaces kicked members cleanly.
                    self.db.execute(
                        "DELETE FROM server_members WHERE server_id = ?1",
                        [&server.id],
                    )?;
                }
            }
            for m in &server.members {
                self.db.execute(
                    "INSERT INTO server_members (server_id, pubkey, name) VALUES (?1, ?2, ?3)
                     ON CONFLICT(server_id, pubkey) DO UPDATE SET
                       name = CASE WHEN excluded.name != '' THEN excluded.name ELSE server_members.name END",
                    params![server.id, m.pubkey, m.name],
                )?;
            }
            Ok(())
        })();
        if res.is_ok() {
            self.db.execute_batch("COMMIT;")?;
        } else {
            let _ = self.db.execute_batch("ROLLBACK;");
        }
        res
    }

    pub fn set_server_icon(&self, server_id: &str, icon_b64: Option<&str>, rev: u64) -> Result<()> {
        self.db.execute(
            "UPDATE servers SET icon_b64 = ?1, rev = ?2 WHERE id = ?3",
            params![icon_b64, rev as i64, server_id],
        )?;
        Ok(())
    }

    pub fn upsert_server_member(&self, server_id: &str, pubkey: &str, name: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO server_members (server_id, pubkey, name) VALUES (?1, ?2, ?3)
             ON CONFLICT(server_id, pubkey) DO UPDATE SET
               name = CASE WHEN excluded.name != '' THEN excluded.name ELSE server_members.name END",
            params![server_id, pubkey, name],
        )?;
        Ok(())
    }

    pub fn remove_server_member(&self, server_id: &str, pubkey: &str) -> Result<()> {
        self.db.execute(
            "DELETE FROM server_members WHERE server_id = ?1 AND pubkey = ?2",
            params![server_id, pubkey],
        )?;
        Ok(())
    }

    pub fn delete_server_channel(&self, server_id: &str, channel_id: &str) -> Result<()> {
        let cid = server_channel_chat_id(server_id, channel_id);
        let metas: Vec<String> = self
            .db
            .prepare("SELECT meta FROM messages WHERE chat_id = ?1 AND meta IS NOT NULL")
            .ok()
            .map(|mut stmt| {
                stmt.query_map([&cid], |row| row.get::<_, String>(0))
                    .ok()
                    .into_iter()
                    .flatten()
                    .flatten()
                    .collect()
            })
            .unwrap_or_default();
        self.db.execute_batch("BEGIN IMMEDIATE;")?;
        let res = (|| -> Result<()> {
            self.db.execute(
                "DELETE FROM reactions WHERE msg_id IN (SELECT id FROM messages WHERE chat_id = ?1)",
                [&cid],
            )?;
            self.db.execute("DELETE FROM messages WHERE chat_id = ?1", [&cid])?;
            self.db.execute("DELETE FROM read_state WHERE chat_id = ?1", [&cid])?;
            self.db.execute(
                "DELETE FROM server_channels WHERE server_id = ?1 AND id = ?2",
                params![server_id, channel_id],
            )?;
            Ok(())
        })();
        if res.is_ok() {
            self.db.execute_batch("COMMIT;")?;
            for meta in metas {
                self.remove_attachment_from_meta(Some(&meta));
            }
        } else {
            let _ = self.db.execute_batch("ROLLBACK;");
        }
        res
    }

    pub fn delete_server(&self, server_id: &str) -> Result<()> {
        let prefix = format!("srv:{server_id}:%");
        let metas: Vec<String> = self
            .db
            .prepare("SELECT meta FROM messages WHERE chat_id LIKE ?1 AND meta IS NOT NULL")
            .ok()
            .map(|mut stmt| {
                stmt.query_map([&prefix], |row| row.get::<_, String>(0))
                    .ok()
                    .into_iter()
                    .flatten()
                    .flatten()
                    .collect()
            })
            .unwrap_or_default();
        self.db.execute_batch("BEGIN IMMEDIATE;")?;
        let res = (|| -> Result<()> {
            self.db.execute(
                "DELETE FROM reactions WHERE msg_id IN (SELECT id FROM messages WHERE chat_id LIKE ?1)",
                [&prefix],
            )?;
            self.db.execute("DELETE FROM messages WHERE chat_id LIKE ?1", [&prefix])?;
            self.db.execute("DELETE FROM read_state WHERE chat_id LIKE ?1", [&prefix])?;
            self.db.execute("DELETE FROM server_channels WHERE server_id = ?1", [server_id])?;
            self.db.execute("DELETE FROM server_members WHERE server_id = ?1", [server_id])?;
            self.db.execute("DELETE FROM servers WHERE id = ?1", [server_id])?;
            Ok(())
        })();
        if res.is_ok() {
            self.db.execute_batch("COMMIT;")?;
            for meta in metas {
                self.remove_attachment_from_meta(Some(&meta));
            }
        } else {
            let _ = self.db.execute_batch("ROLLBACK;");
        }
        res
    }

    fn server_channels(&self, server_id: &str) -> Vec<ServerChannel> {
        let Ok(mut stmt) = self.db.prepare(
            "SELECT id, name, kind, position FROM server_channels
             WHERE server_id = ?1 ORDER BY position ASC, id ASC",
        ) else {
            return Vec::new();
        };
        stmt.query_map([server_id], |row| {
            Ok(ServerChannel {
                id: row.get(0)?,
                name: row.get(1)?,
                kind: row.get(2)?,
                position: row.get(3)?,
            })
        })
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .collect()
    }

    fn server_members(&self, server_id: &str) -> Vec<ServerMember> {
        let Ok(mut stmt) = self.db.prepare(
            "SELECT pubkey, name FROM server_members WHERE server_id = ?1 ORDER BY pubkey ASC",
        ) else {
            return Vec::new();
        };
        stmt.query_map([server_id], |row| {
            Ok(ServerMember {
                pubkey: row.get(0)?,
                name: row.get(1)?,
            })
        })
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .collect()
    }

    pub fn servers(&self) -> Vec<Server> {
        let Ok(mut stmt) = self.db.prepare(
            "SELECT id, name, owner, key, rev, icon_b64, created_at FROM servers ORDER BY created_at ASC",
        ) else {
            return Vec::new();
        };
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Vec<u8>>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            })
            .ok();
        let mut out = Vec::new();
        if let Some(rows) = rows {
            for r in rows.flatten() {
                let Ok(key) = <[u8; 32]>::try_from(r.3.as_slice()) else {
                    continue;
                };
                let channels = self.server_channels(&r.0);
                let members = self.server_members(&r.0);
                out.push(Server {
                    id: r.0,
                    name: r.1,
                    owner: r.2,
                    key,
                    rev: r.4.max(0) as u64,
                    icon_b64: r.5,
                    channels,
                    members,
                    created_at: r.6.max(0) as u64,
                });
            }
        }
        out
    }

    pub fn server(&self, server_id: &str) -> Option<Server> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT id, name, owner, key, rev, icon_b64, created_at FROM servers WHERE id = ?1",
            )
            .ok()?;
        let r = stmt
            .query_row([server_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Vec<u8>>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            })
            .ok()?;
        let key: [u8; 32] = r.3.as_slice().try_into().ok()?;
        let channels = self.server_channels(&r.0);
        let members = self.server_members(&r.0);
        Some(Server {
            id: r.0,
            name: r.1,
            owner: r.2,
            key,
            rev: r.4.max(0) as u64,
            icon_b64: r.5,
            channels,
            members,
            created_at: r.6.max(0) as u64,
        })
    }

    pub fn server_member_name(&self, pubkey_b64: &str) -> Option<String> {
        self.db
            .query_row(
                "SELECT name FROM server_members WHERE pubkey = ?1 AND name != '' LIMIT 1",
                [pubkey_b64],
                |row| row.get::<_, String>(0),
            )
            .ok()
    }

    /// Inserts a message idempotently (by `id`). Returns `true` if it was newly added.
    pub fn insert_message(&self, msg: &ChatMessage) -> Result<bool> {
        let changed = self.db.execute(
            "INSERT OR IGNORE INTO messages (id, chat_id, sender, sender_name, ts, kind, body, meta, reply_to, edited)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                msg.id,
                msg.chat_id,
                msg.sender,
                msg.sender_name,
                msg.ts as i64,
                msg.kind,
                msg.body,
                msg.meta,
                msg.reply_to,
                if msg.edited { 1i64 } else { 0i64 }
            ],
        )?;
        Ok(changed > 0)
    }

    /// Inserts a synced message, and if it already exists with `edited = true`,
    /// updates its text body when `chat_id` and `sender` match.
    pub fn upsert_synced_message(&self, msg: &ChatMessage) -> Result<bool> {
        if self.insert_message(msg)? {
            return Ok(true);
        }
        if msg.edited && msg.kind == "text" {
            return self.edit_message(&msg.chat_id, &msg.id, &msg.sender, &msg.body);
        }
        Ok(false)
    }

    pub fn edit_message(
        &self,
        chat_id: &str,
        id: &str,
        sender: &str,
        new_body: &str,
    ) -> Result<bool> {
        let changed = self.db.execute(
            "UPDATE messages SET body = ?1, edited = 1
             WHERE id = ?2 AND chat_id = ?3 AND sender = ?4 AND kind = 'text'",
            params![new_body, id, chat_id, sender],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_message(&self, chat_id: &str, id: &str, sender: &str) -> Result<bool> {
        let meta: Option<String> = self
            .db
            .query_row(
                "SELECT meta FROM messages WHERE id = ?1 AND chat_id = ?2 AND sender = ?3",
                params![id, chat_id, sender],
                |row| row.get(0),
            )
            .ok()
            .flatten();
        let changed = self.db.execute(
            "DELETE FROM messages WHERE id = ?1 AND chat_id = ?2 AND sender = ?3",
            params![id, chat_id, sender],
        )?;
        if changed > 0 {
            let _ = self.db.execute("DELETE FROM reactions WHERE msg_id = ?1", [id]);
            self.remove_attachment_from_meta(meta.as_deref());
        }
        Ok(changed > 0)
    }

    pub fn set_reaction(
        &self,
        chat_id: &str,
        msg_id: &str,
        sender: &str,
        emoji: &str,
        on: bool,
    ) -> Result<bool> {
        let exists: bool = self
            .db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE id = ?1 AND chat_id = ?2)",
                params![msg_id, chat_id],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if !exists {
            return Ok(false);
        }
        let changed = if on {
            self.db.execute(
                "INSERT OR IGNORE INTO reactions (msg_id, sender, emoji) VALUES (?1, ?2, ?3)",
                params![msg_id, sender, emoji],
            )?
        } else {
            self.db.execute(
                "DELETE FROM reactions WHERE msg_id = ?1 AND sender = ?2 AND emoji = ?3",
                params![msg_id, sender, emoji],
            )?
        };
        Ok(changed > 0)
    }

    pub fn toggle_reaction(
        &self,
        chat_id: &str,
        msg_id: &str,
        sender: &str,
        emoji: &str,
    ) -> Result<bool> {
        let exists: bool = self
            .db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM reactions WHERE msg_id = ?1 AND sender = ?2 AND emoji = ?3)",
                params![msg_id, sender, emoji],
                |row| row.get(0),
            )
            .unwrap_or(false);
        let on = !exists;
        self.set_reaction(chat_id, msg_id, sender, emoji, on)?;
        Ok(on)
    }

    fn reactions_for_batch(
        &self,
        msg_ids: &[&str],
        my_id: &str,
    ) -> HashMap<String, Vec<ReactionGroup>> {
        let mut map: HashMap<String, Vec<ReactionGroup>> = HashMap::new();
        if msg_ids.is_empty() {
            return map;
        }
        for chunk in msg_ids.chunks(250) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT msg_id, emoji, COUNT(*), MAX(CASE WHEN sender = ?1 THEN 1 ELSE 0 END)
                 FROM reactions WHERE msg_id IN ({placeholders})
                 GROUP BY msg_id, emoji ORDER BY MIN(rowid) ASC"
            );
            let Ok(mut stmt) = self.db.prepare(&sql) else {
                continue;
            };
            let mut bound: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(1 + chunk.len());
            bound.push(&my_id);
            for id in chunk {
                bound.push(id);
            }
            if let Ok(rows) = stmt.query_map(bound.as_slice(), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    ReactionGroup {
                        emoji: row.get(1)?,
                        count: row.get::<_, i64>(2)?.max(0) as usize,
                        me: row.get::<_, i64>(3)? != 0,
                    },
                ))
            }) {
                for (msg_id, grp) in rows.flatten() {
                    map.entry(msg_id).or_default().push(grp);
                }
            }
        }
        map
    }

    pub fn raw_reactions_for_messages(
        &self,
        msg_ids: &[&str],
    ) -> HashMap<String, Vec<(String, String)>> {
        let mut map: HashMap<String, Vec<(String, String)>> = HashMap::new();
        if msg_ids.is_empty() {
            return map;
        }
        for chunk in msg_ids.chunks(250) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT msg_id, sender, emoji FROM reactions
                 WHERE msg_id IN ({placeholders}) ORDER BY rowid ASC"
            );
            let Ok(mut stmt) = self.db.prepare(&sql) else {
                continue;
            };
            let bound: Vec<&dyn rusqlite::ToSql> =
                chunk.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
            if let Ok(rows) = stmt.query_map(bound.as_slice(), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            }) {
                for (msg_id, sender, emoji) in rows.flatten() {
                    map.entry(msg_id).or_default().push((sender, emoji));
                }
            }
        }
        map
    }

    pub fn messages(&self, chat_id: &str, limit: usize) -> Vec<ChatMessage> {
        self.messages_for_user(chat_id, limit, "")
    }

    pub fn messages_for_user(&self, chat_id: &str, limit: usize, my_id: &str) -> Vec<ChatMessage> {
        let Ok(mut stmt) = self.db.prepare(
            "SELECT id, chat_id, sender, sender_name, ts, kind, body, meta, reply_to, edited FROM (
                 SELECT id, chat_id, sender, sender_name, ts, kind, body, meta, reply_to, edited
                 FROM messages WHERE chat_id = ?1 ORDER BY ts DESC, id DESC LIMIT ?2
             ) ORDER BY ts ASC, id ASC",
        ) else {
            return Vec::new();
        };
        let mut out: Vec<ChatMessage> = stmt
            .query_map(params![chat_id, limit as i64], |row| {
                Ok(ChatMessage {
                    id: row.get(0)?,
                    chat_id: row.get(1)?,
                    sender: row.get(2)?,
                    sender_name: row.get(3)?,
                    ts: row.get::<_, i64>(4)?.max(0) as u64,
                    kind: row.get(5)?,
                    body: row.get(6)?,
                    meta: row.get(7)?,
                    reply_to: row.get(8)?,
                    edited: row.get::<_, i64>(9).unwrap_or(0) != 0,
                    reactions: Vec::new(),
                })
            })
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        let ids: Vec<&str> = out.iter().map(|m| m.id.as_str()).collect();
        let mut reactions = self.reactions_for_batch(&ids, my_id);
        for msg in &mut out {
            if let Some(list) = reactions.remove(&msg.id) {
                msg.reactions = list;
            }
        }
        out
    }

    pub fn messages_since(&self, chat_id: &str, after_ts: u64, limit: usize) -> Vec<ChatMessage> {
        let Ok(mut stmt) = self.db.prepare(
            "SELECT id, chat_id, sender, sender_name, ts, kind, body, meta, reply_to, edited
             FROM messages WHERE chat_id = ?1 AND ts >= ?2 ORDER BY ts ASC, id ASC LIMIT ?3",
        ) else {
            return Vec::new();
        };
        stmt.query_map(params![chat_id, after_ts as i64, limit as i64], |row| {
            Ok(ChatMessage {
                id: row.get(0)?,
                chat_id: row.get(1)?,
                sender: row.get(2)?,
                sender_name: row.get(3)?,
                ts: row.get::<_, i64>(4)?.max(0) as u64,
                kind: row.get(5)?,
                body: row.get(6)?,
                meta: row.get(7)?,
                reply_to: row.get(8)?,
                edited: row.get::<_, i64>(9).unwrap_or(0) != 0,
                reactions: Vec::new(),
            })
        })
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .collect()
    }

    pub fn latest_ts(&self, chat_id: &str) -> u64 {
        self.db
            .query_row(
                "SELECT COALESCE(MAX(ts), 0) FROM messages WHERE chat_id = ?1",
                [chat_id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0)
            .max(0) as u64
    }

    pub fn mark_read(&self, chat_id: &str, ts: u64) {
        let _ = self.db.execute(
            "INSERT INTO read_state (chat_id, last_read_ts) VALUES (?1, ?2)
             ON CONFLICT(chat_id) DO UPDATE SET last_read_ts = MAX(last_read_ts, excluded.last_read_ts)",
            params![chat_id, ts as i64],
        );
    }

    pub fn summaries(&self, my_short_id: &str) -> HashMap<String, ChatSummary> {
        let mut map: HashMap<String, ChatSummary> = HashMap::new();
        let Ok(mut stmt) = self.db.prepare(
            "SELECT m.chat_id, m.ts, m.kind, m.body,
                    COALESCE((SELECT COUNT(*) FROM messages u
                              LEFT JOIN read_state r ON r.chat_id = u.chat_id
                              WHERE u.chat_id = m.chat_id
                                AND u.sender != ?1
                                AND u.ts > COALESCE(r.last_read_ts, 0)), 0)
             FROM messages m
             WHERE NOT EXISTS (
                 SELECT 1 FROM messages n
                 WHERE n.chat_id = m.chat_id
                   AND (n.ts > m.ts OR (n.ts = m.ts AND n.rowid > m.rowid))
             )",
        ) else {
            return map;
        };
        if let Ok(rows) = stmt.query_map([my_short_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        }) {
            for (chat_id, ts, kind, body, unread) in rows.flatten() {
                let preview = match kind.as_str() {
                    "image" => "Изображение".into(),
                    "file" => format!("Файл: {body}"),
                    "call" => "Звонок".into(),
                    "invite" => "Приглашение в игру".into(),
                    _ => body.chars().take(60).collect(),
                };
                map.insert(
                    chat_id.clone(),
                    ChatSummary {
                        chat_id,
                        last_ts: ts.max(0) as u64,
                        last_preview: preview,
                        unread: unread.max(0) as u32,
                    },
                );
            }
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_store_persists_groups_messages_and_unread_counts() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).unwrap();
        let group = Group {
            id: "g1".into(),
            name: "Кооп".into(),
            key: [7u8; 32],
            members: vec!["a".into(), "b".into()],
            created_at: 100,
        };
        store.upsert_group(&group).unwrap();
        assert_eq!(store.groups().len(), 1);
        assert_eq!(store.group("g1").unwrap().members.len(), 2);

        let chat_id = group.chat_id();
        let m1 = ChatMessage {
            id: "m1".into(),
            chat_id: chat_id.clone(),
            sender: "peer1".into(),
            sender_name: "Alex".into(),
            ts: 101,
            kind: "text".into(),
            body: "Го играть".into(),
            meta: None,
            ..Default::default()
        };
        assert!(store.insert_message(&m1).unwrap());
        // Duplicate insert must be ignored (gossip/ntfy idempotency).
        assert!(!store.insert_message(&m1).unwrap());

        let summaries = store.summaries("me");
        assert_eq!(summaries[&chat_id].unread, 1);
        assert_eq!(summaries[&chat_id].last_preview, "Го играть");

        store.mark_read(&chat_id, 101);
        assert_eq!(store.summaries("me")[&chat_id].unread, 0);
        assert_eq!(store.messages(&chat_id, 50).len(), 1);
        assert_eq!(store.messages_since(&chat_id, 100, 50).len(), 1);
    }

    #[test]
    fn summary_uses_newest_timestamp_not_insertion_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).unwrap();
        let chat = "dm:peer";
        let message = |id: &str, ts: u64, body: &str| ChatMessage {
            id: id.into(),
            chat_id: chat.into(),
            sender: "peer".into(),
            sender_name: "Alex".into(),
            ts,
            kind: "text".into(),
            body: body.into(),
            meta: None,
            ..Default::default()
        };
        assert!(store.insert_message(&message("new", 200, "new")).unwrap());
        // Gossip backfill: an older message arrives after a newer one, so its
        // rowid is higher. The preview must still follow the timestamp.
        assert!(store.insert_message(&message("old", 100, "old")).unwrap());
        let summary = &store.summaries("me")[chat];
        assert_eq!(summary.last_ts, 200);
        assert_eq!(summary.last_preview, "new");
        assert_eq!(summary.unread, 2);
    }

    #[test]
    fn reply_edit_delete_and_reactions() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).unwrap();
        let chat = "dm:peer";
        let m1 = ChatMessage {
            id: "m1".into(),
            chat_id: chat.into(),
            sender: "me".into(),
            sender_name: "Me".into(),
            ts: 100,
            kind: "text".into(),
            body: "hello".into(),
            ..Default::default()
        };
        let m2 = ChatMessage {
            id: "m2".into(),
            chat_id: chat.into(),
            sender: "peer".into(),
            sender_name: "Alex".into(),
            ts: 105,
            kind: "text".into(),
            body: "reply".into(),
            reply_to: Some("m1".into()),
            ..Default::default()
        };
        assert!(store.insert_message(&m1).unwrap());
        assert!(store.insert_message(&m2).unwrap());

        // Only the author in the matching chat can edit, react, or delete.
        assert!(!store.edit_message("dm:other", "m1", "me", "cross-chat").unwrap());
        assert!(!store.edit_message(chat, "m1", "peer", "hacked").unwrap());
        assert!(store.edit_message(chat, "m1", "me", "hello edited").unwrap());
        assert!(!store.set_reaction("dm:other", "m1", "peer", "👍", true).unwrap());
        assert!(!store.set_reaction(chat, "nonexistent", "peer", "👍", true).unwrap());
        assert!(store.toggle_reaction(chat, "m1", "me", "👍").unwrap());
        assert!(store.set_reaction(chat, "m1", "peer", "👍", true).unwrap());

        let msgs = store.messages_for_user(chat, 50, "me");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].body, "hello edited");
        assert!(msgs[0].edited);
        assert_eq!(msgs[0].reactions.len(), 1);
        assert_eq!(msgs[0].reactions[0].emoji, "👍");
        assert_eq!(msgs[0].reactions[0].count, 2);
        assert!(msgs[0].reactions[0].me);
        assert_eq!(msgs[1].reply_to.as_deref(), Some("m1"));

        // Toggle off own reaction.
        assert!(!store.toggle_reaction(chat, "m1", "me", "👍").unwrap());
        let msgs = store.messages_for_user(chat, 50, "me");
        assert_eq!(msgs[0].reactions[0].count, 1);
        assert!(!msgs[0].reactions[0].me);

        // Delete removes message and cascades reactions (scoped by chat_id).
        assert!(!store.delete_message("dm:other", "m1", "me").unwrap());
        assert!(!store.delete_message(chat, "m1", "peer").unwrap());
        assert!(store.delete_message(chat, "m1", "me").unwrap());
        let msgs = store.messages_for_user(chat, 50, "me");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].id, "m2");
    }

    #[test]
    fn server_channels_revisions_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).unwrap();
        let srv = Server {
            id: "srv01".into(),
            name: "Squad".into(),
            owner: URL_SAFE_NO_PAD.encode([1u8; 32]),
            key: [9u8; 32],
            rev: 1,
            icon_b64: None,
            channels: vec![
                ServerChannel { id: "general".into(), name: "общее".into(), kind: "text".into(), position: 0 },
                ServerChannel { id: "voice1".into(), name: "фан".into(), kind: "voice".into(), position: 1 },
            ],
            members: vec![ServerMember { pubkey: URL_SAFE_NO_PAD.encode([1u8; 32]), name: "roud".into() }],
            created_at: 100,
        };
        store.upsert_server(&srv).unwrap();
        assert_eq!(store.servers().len(), 1);
        assert_eq!(store.server("srv01").unwrap().channels.len(), 2);

        // Stale rev=0 must not overwrite rev=1 name/channels, but still merges members.
        let mut stale = srv.clone();
        stale.name = "Old".into();
        stale.rev = 0;
        stale.members.push(ServerMember { pubkey: URL_SAFE_NO_PAD.encode([2u8; 32]), name: "alex".into() });
        store.upsert_server(&stale).unwrap();
        let cur = store.server("srv01").unwrap();
        assert_eq!(cur.name, "Squad");
        assert_eq!(cur.members.len(), 2);

        // Newer rev=2 updates name and channel list.
        let mut newer = cur.clone();
        newer.name = "New Squad".into();
        newer.rev = 2;
        newer.channels.push(ServerChannel { id: "voice2".into(), name: "игра".into(), kind: "voice".into(), position: 2 });
        store.upsert_server(&newer).unwrap();
        assert_eq!(store.server("srv01").unwrap().name, "New Squad");
        assert_eq!(store.server("srv01").unwrap().channels.len(), 3);

        // Delete removes server and its channel messages.
        let cid = server_channel_chat_id("srv01", "general");
        assert_eq!(parse_server_chat_id(&cid), Some(("srv01", "general")));
        store.insert_message(&ChatMessage {
            id: "sm1".into(),
            chat_id: cid.clone(),
            sender: "me".into(),
            sender_name: "roud".into(),
            ts: 101,
            kind: "text".into(),
            body: "yo".into(),
            ..Default::default()
        }).unwrap();
        store.delete_server("srv01").unwrap();
        assert!(store.server("srv01").is_none());
        assert!(store.messages_for_user(&cid, 10, "me").is_empty());
    }
}
