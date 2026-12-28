//! The legacy state file maps strings to server job IDs. Keep the original
//! account:header entry. Two optional entries for that same job bind the exact
//! payload and the first preparation time, without saving reports or filenames.
use std::collections::HashMap;

use anyhow::{ensure, Result};
use sha2::{Digest, Sha256};

type State = HashMap<String, String>;

/// Only reused for the same account, service, input manifest and selected fights.
#[derive(Clone, Debug)]
pub struct PreparseStamp {
    owner: String,
    key: String,
    published_at: String,
}

impl PreparseStamp {
    pub fn published_at(&self) -> &str {
        &self.published_at
    }

    pub(crate) fn find(
        state: &State,
        owner: &str,
        origin: &str,
        source_manifest: &str,
        paths: Option<&[String]>,
    ) -> Result<Self> {
        let selected = paths.map(|v| {
            let mut sorted = v.to_vec();
            sorted.sort();
            sorted
        });
        let inputs = serde_json::to_vec(&(origin, source_manifest, selected))?;
        let scope = hex::encode(Sha256::digest(inputs));
        let prefix = format!("{owner}:preparse-v1:{scope}:");
        let mut stamps = state.keys().filter_map(|k| k.strip_prefix(&prefix));
        let published_at = match stamps.next() {
            Some(at) => {
                ensure!(stamps.next().is_none() && chrono::DateTime::parse_from_rfc3339(at).is_ok(),
                    "预解析续传记录冲突，请检查账号上传任务");
                at.to_owned()
            }
            None => crate::ledger::now_iso(),
        };
        Ok(Self { owner: owner.to_owned(), key: prefix + &published_at, published_at })
    }
}

pub(crate) struct ResumeKeys<'a> {
    header: String,
    payload_prefix: String,
    payload: String,
    prepared: Option<&'a str>,
}

impl<'a> ResumeKeys<'a> {
    pub(crate) fn new(
        owner: &str,
        header: &str,
        payload: &str,
        stamp: Option<&'a PreparseStamp>,
    ) -> Result<Self> {
        ensure!(stamp.is_none_or(|s| s.owner == owner), "上传账号已变化，请重新选择");
        let payload_prefix = format!("{owner}:payload-v1:");
        Ok(Self {
            header: format!("{owner}:{header}"),
            payload: format!("{payload_prefix}{header}:{payload}"),
            payload_prefix,
            prepared: stamp.map(|s| s.key.as_str()),
        })
    }

    pub(crate) fn existing(&self, state: &State) -> Result<Option<String>> {
        let by_header = state.get(&self.header);
        let by_source = self.prepared.and_then(|key| state.get(key));
        if let (Some(left), Some(right)) = (by_header, by_source) {
            ensure!(left == right, "存在不同的续传任务，请检查账号上传任务");
        }
        Ok(by_header.or(by_source).cloned())
    }

    /// A previous build may have only the header entry. Never downgrade a
    /// new job to that check if the compressed bytes or the header changed.
    pub(crate) fn check(&self, state: &State, id: &str) -> Result<()> {
        let has_digest = state.iter().any(|(k, v)| v == id && k.starts_with(&self.payload_prefix));
        ensure!(
            state.get(&self.header).is_some_and(|v| v == id)
            && (!has_digest || state.get(&self.payload).is_some_and(|v| v == id)),
            "压缩包与上次上传的数据不一致，未续传。请使用原文件或取消旧任务。"
        );
        Ok(())
    }

    pub(crate) fn remember(&self, state: &mut State, id: &str) {
        state.insert(self.header.clone(), id.to_owned());
        state.insert(self.payload.clone(), id.to_owned());
        if let Some(key) = self.prepared {
            state.insert(key.to_owned(), id.to_owned());
        }
    }
}

pub(crate) fn forget(state: &mut State, owner: &str, id: &str) {
    let prefix = format!("{owner}:");
    state.retain(|k, v| !(k.starts_with(&prefix) && v == id));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_time_is_bound_to_account_origin_file_and_selection() {
        let mut state = State::new();
        let one = ["a".to_owned()];
        let mut stamp = PreparseStamp::find(&state, "7", "a", "input", Some(&one)).unwrap();
        // Pin a past timestamp so this test never depends on timer resolution.
        let at = "2025-02-01T10:11:12.123Z";
        stamp.key = stamp.key.replace(stamp.published_at(), at);
        stamp.published_at = at.to_owned();
        let keys = ResumeKeys::new("7", "report", "compressed", Some(&stamp)).unwrap();
        keys.remember(&mut state, "abc");
        assert_eq!(keys.existing(&state).unwrap().as_deref(), Some("abc"));
        let restore = PreparseStamp::find(&state, "7", "a", "input", Some(&one)).unwrap();
        assert_eq!(restore.published_at(), at);
        for (uid, site, source, paths) in [
            ("8", "a", "input", Some(one.as_slice())),
            ("7", "b", "input", Some(one.as_slice())),
            ("7", "a", "changed", Some(one.as_slice())),
            ("7", "a", "input", None),
            ("7", "a", "input", Some(["b".to_owned()].as_slice())),
        ] {
            let other = PreparseStamp::find(&state, uid, site, source, paths).unwrap();
            assert_ne!(other.key, stamp.key);
            assert_ne!(other.published_at(), at);
        }
        assert!(ResumeKeys::new("8", "report", "compressed", Some(&restore)).is_err());
        let changed = ResumeKeys::new("7", "different", "bytes", Some(&restore)).unwrap();
        assert_eq!(changed.existing(&state).unwrap().as_deref(), Some("abc"));
        assert!(changed.check(&state, "abc").is_err());
        state.insert("7:different".to_owned(), "other".to_owned());
        assert!(changed.existing(&state).is_err());
    }
}
