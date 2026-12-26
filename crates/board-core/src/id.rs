//! Typed ids: a prefix plus a `UUIDv7` in 26 lowercase base32hex characters
//! (time-sortable, URL-safe), e.g. `tsk_06gr2l8n7trn17587jf45liu1g`.

use std::fmt;
use std::str::FromStr;

use data_encoding::BASE32HEX_NOPAD;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

use crate::error::CoreError;

/// Length of the encoded UUID part of an id.
const ENCODED_LEN: usize = 26;

fn encode(uuid: Uuid) -> String {
    BASE32HEX_NOPAD.encode(uuid.as_bytes()).to_ascii_lowercase()
}

fn decode(field: &'static str, prefix: &str, s: &str) -> Result<Uuid, CoreError> {
    let rest = s.strip_prefix(prefix).ok_or_else(|| {
        CoreError::invalid(field, format!("expected an id starting with `{prefix}`"))
    })?;
    if rest.len() != ENCODED_LEN {
        return Err(CoreError::invalid(field, "malformed id"));
    }
    let bytes = BASE32HEX_NOPAD
        .decode(rest.to_ascii_uppercase().as_bytes())
        .map_err(|_| CoreError::invalid(field, "malformed id"))?;
    let bytes: [u8; 16] = bytes
        .try_into()
        .map_err(|_| CoreError::invalid(field, "malformed id"))?;
    let uuid = Uuid::from_bytes(bytes);
    // Reject non-canonical spellings so one id has exactly one string form.
    if encode(uuid) != rest {
        return Err(CoreError::invalid(field, "malformed id"));
    }
    Ok(uuid)
}

macro_rules! typed_id {
    ($(#[$doc:meta])* $name:ident, $prefix:literal, $field:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(Uuid);

        impl $name {
            /// The string prefix of this id kind, including the underscore.
            pub const PREFIX: &'static str = $prefix;

            /// A new, time-ordered id.
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }

            /// Wraps an existing UUID (stores reading their own rows).
            pub fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid)
            }

            /// The underlying UUID.
            pub fn as_uuid(&self) -> Uuid {
                self.0
            }

            /// Whether `s` looks like this kind of id (has the prefix).
            pub fn looks_like(s: &str) -> bool {
                s.starts_with($prefix)
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str($prefix)?;
                f.write_str(&encode(self.0))
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(self, f)
            }
        }

        impl FromStr for $name {
            type Err = CoreError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                decode($field, $prefix, s).map(Self)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = String::deserialize(d)?;
                s.parse().map_err(serde::de::Error::custom)
            }
        }

        #[cfg(feature = "json-schema")]
        impl schemars::JsonSchema for $name {
            fn inline_schema() -> bool {
                true
            }

            fn schema_name() -> std::borrow::Cow<'static, str> {
                std::borrow::Cow::Borrowed(stringify!($name))
            }

            fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                crate::schema::string(concat!("A `", $prefix, "…` id."))
            }
        }
    };
}

typed_id!(
    /// The database's stable identity, included in every event cursor.
    ///
    /// A store makes its id with [`StoreId::new`], so a generated store id
    /// is a `UUIDv7`. A store id read back with [`StoreId::from_uuid`] or
    /// parsed from text keeps the UUID version that it has.
    StoreId, "dbs_", "store_id"
);
typed_id!(
    /// A registered agent.
    AgentId, "agt_", "agent_id"
);
typed_id!(
    /// A project item.
    ProjectId, "prj_", "project_id"
);
typed_id!(
    /// A board.
    BoardId, "brd_", "board_id"
);
typed_id!(
    /// A board-scoped label.
    LabelId, "lbl_", "label_id"
);
typed_id!(
    /// A status (column) of a board and item kind.
    StatusId, "sts_", "status_id"
);
typed_id!(
    /// A task.
    TaskId, "tsk_", "task_id"
);
typed_id!(
    /// A comment or progress note.
    CommentId, "cmt_", "comment_id"
);
typed_id!(
    /// A file attachment on an item or comment.
    AttachmentId, "att_", "attachment_id"
);
typed_id!(
    /// A direct message or notification in an agent's inbox.
    MessageId, "msg_", "message_id"
);
typed_id!(
    /// A stable identity for one structured wait question group.
    WaitId, "wqt_", "wait_id"
);
typed_id!(
    /// A wiki page whose identity does not change when its path changes.
    WikiPageId, "wpg_", "wiki_page_id"
);
typed_id!(
    /// A project-scoped milestone.
    MilestoneId, "mil_", "milestone_id"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_display_and_parse() {
        let id = TaskId::new();
        let s = id.to_string();
        assert!(s.starts_with("tsk_"));
        assert_eq!(s.len(), 4 + ENCODED_LEN);
        assert_eq!(s.parse::<TaskId>().unwrap(), id);
    }

    #[test]
    fn rejects_wrong_prefix_and_garbage() {
        let s = TaskId::new().to_string().replacen("tsk_", "prj_", 1);
        assert!(s.parse::<TaskId>().is_err());
        assert!("tsk_short".parse::<TaskId>().is_err());
        assert!("tsk_ZZZZZZZZZZZZZZZZZZZZZZZZZZ".parse::<TaskId>().is_err());
    }

    #[test]
    fn ids_sort_by_creation_time() {
        let a = TaskId::new();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = TaskId::new();
        assert!(a.to_string() < b.to_string());
    }

    #[test]
    fn serde_uses_the_string_form() {
        let id = ProjectId::new();
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, format!("\"{id}\""));
        assert_eq!(serde_json::from_str::<ProjectId>(&json).unwrap(), id);
    }
}
