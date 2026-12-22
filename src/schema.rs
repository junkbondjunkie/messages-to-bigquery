//! BigQuery table definitions. Every table also gets `account`, `on_mac` and
//! `loaded_at`, which the merge maintains.

use serde_json::{Value, json};

pub struct Field {
    pub name: &'static str,
    pub kind: &'static str,
    /// Nested fields, for a repeated record.
    pub nested: &'static [(&'static str, &'static str)],
}

pub struct Table {
    pub name: &'static str,
    pub keys: &'static [&'static str],
    pub fields: &'static [Field],
}

const fn f(name: &'static str, kind: &'static str) -> Field {
    Field {
        name,
        kind,
        nested: &[],
    }
}

pub static TABLES: [Table; 5] = [
    Table {
        name: "messages",
        keys: &["message_id"],
        fields: &[
            f("message_id", "STRING"),
            f("conversation_id", "STRING"),
            f("is_from_me", "BOOL"),
            f("sender", "STRING"),
            f("sender_name", "STRING"),
            f("sent_at", "TIMESTAMP"),
            f("delivered_at", "TIMESTAMP"),
            f("read_at", "TIMESTAMP"),
            f("text", "STRING"),
            f("subject", "STRING"),
            f("service", "STRING"),
            f("kind", "STRING"),
            f("app_id", "STRING"),
            f("reply_to_message_id", "STRING"),
            f("attachment_count", "INT64"),
            f("is_edited", "BOOL"),
            f("is_unsent", "BOOL"),
            f("in_recently_deleted", "BOOL"),
            f("edited_at", "TIMESTAMP"),
            Field {
                name: "edit_history",
                kind: "RECORD",
                nested: &[
                    ("part", "INT64"),
                    ("edited_at", "TIMESTAMP"),
                    ("text", "STRING"),
                ],
            },
        ],
    },
    Table {
        name: "reactions",
        keys: &["reaction_id"],
        fields: &[
            f("reaction_id", "STRING"),
            f("message_id", "STRING"),
            f("message_part", "INT64"),
            f("conversation_id", "STRING"),
            f("is_from_me", "BOOL"),
            f("sender", "STRING"),
            f("sender_name", "STRING"),
            f("reaction", "STRING"),
            f("is_removed", "BOOL"),
            f("reacted_at", "TIMESTAMP"),
        ],
    },
    Table {
        name: "conversations",
        keys: &["conversation_id"],
        fields: &[
            f("conversation_id", "STRING"),
            f("identifier", "STRING"),
            f("group_name", "STRING"),
            f("is_group", "BOOL"),
            f("service", "STRING"),
        ],
    },
    Table {
        name: "participants",
        keys: &["conversation_id", "address"],
        fields: &[
            f("conversation_id", "STRING"),
            f("address", "STRING"),
            f("name", "STRING"),
        ],
    },
    Table {
        name: "attachments",
        keys: &["message_id", "attachment_id"],
        fields: &[
            f("attachment_id", "STRING"),
            f("message_id", "STRING"),
            f("filename", "STRING"),
            f("mac_path", "STRING"),
            f("mime_type", "STRING"),
            f("size_bytes", "INT64"),
            f("is_sticker", "BOOL"),
            f("is_downloaded", "BOOL"),
        ],
    },
];

impl Table {
    /// Schema for the load job.
    pub fn load_schema(&self) -> Value {
        let fields: Vec<Value> = self
            .fields
            .iter()
            .map(|field| {
                if field.nested.is_empty() {
                    json!({"name": field.name, "type": field.kind})
                } else {
                    let nested: Vec<Value> = field
                        .nested
                        .iter()
                        .map(|(name, kind)| json!({"name": name, "type": kind}))
                        .collect();
                    json!({"name": field.name, "type": "RECORD", "mode": "REPEATED", "fields": nested})
                }
            })
            .collect();
        json!({ "fields": fields })
    }

    fn columns(&self) -> String {
        let columns: Vec<String> = self
            .fields
            .iter()
            .map(|field| {
                if field.nested.is_empty() {
                    format!("`{}` {}", field.name, field.kind)
                } else {
                    let nested: Vec<String> = field
                        .nested
                        .iter()
                        .map(|(name, kind)| format!("`{name}` {kind}"))
                        .collect();
                    format!("`{}` ARRAY<STRUCT<{}>>", field.name, nested.join(", "))
                }
            })
            .collect();
        columns.join(", ")
    }

    pub fn create_sql(&self, dataset: &str) -> String {
        format!(
            "CREATE TABLE IF NOT EXISTS `{dataset}.{}` \
             (`account` STRING, {}, `on_mac` BOOL, `loaded_at` TIMESTAMP)",
            self.name,
            self.columns()
        )
    }

    /// A staging table deletes itself after a day if a run is cut off.
    pub fn create_staging_sql(&self, dataset: &str, staging: &str) -> String {
        format!(
            "CREATE TABLE `{dataset}.{staging}` ({}) OPTIONS \
             (expiration_timestamp = TIMESTAMP_ADD(CURRENT_TIMESTAMP(), INTERVAL 1 DAY))",
            self.columns()
        )
    }

    /// Upsert one account's staging rows by key, leaving other accounts' rows
    /// alone. Two people in one chat can have the same IDs, so the account is
    /// part of every key. On a full load, the account's rows that are no longer
    /// on the Mac are kept and marked `on_mac = FALSE`.
    pub fn merge_sql(
        &self,
        dataset: &str,
        staging: &str,
        account: &str,
        full_load: bool,
    ) -> String {
        let mut on = vec![format!("t.account = '{account}'")];
        on.extend(self.keys.iter().map(|key| format!("t.`{key}` = s.`{key}`")));
        let set: Vec<String> = self
            .fields
            .iter()
            .filter(|field| !self.keys.contains(&field.name))
            .map(|field| format!("`{0}` = s.`{0}`", field.name))
            .collect();
        let names: Vec<String> = self
            .fields
            .iter()
            .map(|x| format!("`{}`", x.name))
            .collect();
        let values: Vec<String> = self
            .fields
            .iter()
            .map(|x| format!("s.`{}`", x.name))
            .collect();
        let missing = if full_load {
            format!(
                " WHEN NOT MATCHED BY SOURCE AND t.account = '{account}' AND t.on_mac \
                 THEN UPDATE SET on_mac = FALSE"
            )
        } else {
            String::new()
        };
        format!(
            "MERGE `{dataset}.{table}` t USING `{dataset}.{staging}` s ON {on} \
             WHEN MATCHED THEN UPDATE SET {set}, on_mac = TRUE, loaded_at = CURRENT_TIMESTAMP() \
             WHEN NOT MATCHED THEN INSERT (account, {names}, on_mac, loaded_at) \
             VALUES ('{account}', {values}, TRUE, CURRENT_TIMESTAMP()){missing}",
            table = self.name,
            on = on.join(" AND "),
            set = set.join(", "),
            names = names.join(", "),
            values = values.join(", "),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_touches_only_its_own_account() {
        for table in &TABLES {
            let sql = table.merge_sql("d", "staging", "ada", true);
            assert!(sql.contains("ON t.account = 'ada' AND t."), "{sql}");
            assert!(
                sql.contains("NOT MATCHED BY SOURCE AND t.account = 'ada'"),
                "{sql}"
            );
            assert!(sql.contains("VALUES ('ada', "), "{sql}");
            let partial = table.merge_sql("d", "staging", "ada", false);
            assert!(!partial.contains("BY SOURCE"), "{partial}");
        }
    }
}
