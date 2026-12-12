//! The [`ResponseStore`] service: recent responses, in memory, the last N per
//! request (ARCHITECTURE.md §5, "Responses").
//!
//! Bodies are [`bytes::Bytes`], so handing out a [`Response`] clone copies no
//! body bytes. Persisting history to `.dispatcher/history/` comes after M1;
//! [`ResponseId`]s are already time-ordered and unique across restarts so it
//! can.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

use crate::action::{now_ms, time_ordered_id};
use crate::id::RequestId;
use crate::mask::SecretMasker;
use crate::transport::TransportResponse;

/// How many responses [`ResponseStore::new`] keeps per request.
pub const DEFAULT_HISTORY_PER_REQUEST: usize = 20;

/// Unique, time-ordered response id: 36 lowercase hex digits (milliseconds,
/// a counter, then random bits), ULID-like. Later responses sort after earlier
/// ones, and ids stay unique across daemon restarts.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ResponseId(String);

impl ResponseId {
    fn generate() -> Self {
        Self(time_ordered_id())
    }

    /// Wraps an id received from a client. Unknown ids simply match nothing.
    pub fn from_string(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ResponseId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for ResponseId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ResponseId({})", self.0)
    }
}

impl JsonSchema for ResponseId {
    fn schema_name() -> Cow<'static, str> {
        "ResponseId".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "Response id, as returned by request.send (time-ordered hex string).",
            "minLength": 1
        })
    }
}

/// A stored response: what the transport returned, plus where it came from.
///
/// `http` is the masked form: every secret value of the send is replaced
/// with `••••` (ARCHITECTURE.md §5, "Secret masking"), so whatever reads the
/// store hands out masked data. The original is kept only for the user's
/// reveal ([`Response::revealed`]), and `Debug` never shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Response {
    pub id: ResponseId,
    /// The workspace the request was sent from (its manifest id); empty
    /// for an inline request sent outside any workspace.
    pub workspace_id: String,
    /// The saved request that was sent; `None` for an ad-hoc request.
    pub request_id: Option<RequestId>,
    /// When the store received it, in Unix milliseconds.
    pub received_at_ms: u64,
    /// Status, headers, body, timing and redirects, with secret values
    /// masked.
    pub http: TransportResponse,
    /// The send's secret values, for masking views derived from `http`
    /// (such as a binary body shown as text). `Debug` shows only a count.
    pub masker: SecretMasker,
    /// Whether masking replaced anything in `http`.
    pub masked: bool,
    /// The response as received, when masking changed it.
    unmasked: Option<Unmasked>,
}

impl Response {
    /// The response as the server sent it, secrets in clear. Only for the
    /// user's own "reveal" in the UI (`response.get`'s `reveal_secrets`,
    /// refused to every other caller); never for agents, logs or records.
    pub fn revealed(&self) -> &TransportResponse {
        self.unmasked.as_ref().map_or(&self.http, |u| &u.0)
    }
}

/// The unmasked response. `Debug` hides it.
#[derive(Clone, PartialEq)]
struct Unmasked(Arc<TransportResponse>);

impl fmt::Debug for Unmasked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Unmasked(..)")
    }
}

/// History key: one queue per (workspace, request), ad-hoc requests sharing
/// the `None` queue of their workspace.
type HistoryKey = (String, Option<RequestId>);

/// Registry service: recent responses, keyed by [`ResponseId`], with a
/// bounded history per request.
pub struct ResponseStore {
    per_request: usize,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    by_id: BTreeMap<ResponseId, Response>,
    /// Oldest first.
    history: HashMap<HistoryKey, VecDeque<ResponseId>>,
}

impl ResponseStore {
    /// A store keeping [`DEFAULT_HISTORY_PER_REQUEST`] responses per request.
    pub fn new() -> Self {
        Self::with_history(DEFAULT_HISTORY_PER_REQUEST)
    }

    /// A store keeping the last `per_request` responses per request (at
    /// least 1).
    pub fn with_history(per_request: usize) -> Self {
        Self {
            per_request: per_request.max(1),
            inner: Mutex::default(),
        }
    }

    /// How many responses are kept per request.
    pub fn history_limit(&self) -> usize {
        self.per_request
    }

    /// Stores a response that holds no secrets and returns its new id. See
    /// [`insert_masked`](Self::insert_masked).
    pub fn insert(
        &self,
        workspace_id: &str,
        request_id: Option<RequestId>,
        response: TransportResponse,
    ) -> ResponseId {
        self.insert_masked(workspace_id, request_id, response, SecretMasker::default())
            .id
    }

    /// Masks `response` with `masker` ([`SecretMasker::mask_response`]),
    /// stores it and returns the stored response (with its new id). Evicts
    /// the oldest responses of the same request beyond the history limit.
    pub fn insert_masked(
        &self,
        workspace_id: &str,
        request_id: Option<RequestId>,
        response: TransportResponse,
        masker: SecretMasker,
    ) -> Response {
        let id = ResponseId::generate();
        let mut http = response.clone();
        let masked = masker.mask_response(&mut http);
        let stored = Response {
            id: id.clone(),
            workspace_id: workspace_id.to_owned(),
            request_id: request_id.clone(),
            received_at_ms: now_ms(),
            http,
            masker,
            masked,
            unmasked: masked.then(|| Unmasked(Arc::new(response))),
        };
        let mut inner = self.lock();
        let Inner { by_id, history } = &mut *inner;
        by_id.insert(id.clone(), stored.clone());
        let queue = history
            .entry((workspace_id.to_owned(), request_id))
            .or_default();
        queue.push_back(id.clone());
        while queue.len() > self.per_request {
            if let Some(old) = queue.pop_front() {
                by_id.remove(&old);
            }
        }
        stored
    }

    /// The response with this id, if it is still kept.
    pub fn get(&self, id: &ResponseId) -> Option<Response> {
        self.lock().by_id.get(id).cloned()
    }

    /// The newest response to a saved request.
    pub fn latest_for(&self, workspace_id: &str, request_id: &RequestId) -> Option<Response> {
        let inner = self.lock();
        let key = (workspace_id.to_owned(), Some(request_id.clone()));
        let id = inner.history.get(&key)?.back()?;
        inner.by_id.get(id).cloned()
    }

    /// The newest response received in a workspace, for any request.
    pub fn latest_in_workspace(&self, workspace_id: &str) -> Option<Response> {
        self.lock()
            .by_id
            .values()
            .rev()
            .find(|r| r.workspace_id == workspace_id)
            .cloned()
    }

    /// The kept responses to a request (`None`: ad-hoc requests), newest
    /// first.
    pub fn history(&self, workspace_id: &str, request_id: Option<&RequestId>) -> Vec<Response> {
        let inner = self.lock();
        let key = (workspace_id.to_owned(), request_id.cloned());
        inner
            .history
            .get(&key)
            .map(|queue| {
                queue
                    .iter()
                    .rev()
                    .filter_map(|id| inner.by_id.get(id).cloned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Number of responses kept, across all workspaces.
    pub fn len(&self) -> usize {
        self.lock().by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    // Poisoning is recovered from: every mutation above leaves the maps
    // consistent at each step that could panic (allocation), at worst keeping
    // one response too many.
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Default for ResponseStore {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for ResponseStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponseStore")
            .field("per_request", &self.per_request)
            .field("len", &self.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::Timing;

    fn resp(status: u16) -> TransportResponse {
        TransportResponse {
            status,
            http_version: "HTTP/1.1".into(),
            url: "http://x/".into(),
            headers: vec![],
            body: bytes::Bytes::from_static(b"hi"),
            timing: Timing::default(),
            redirects: vec![],
            remote_addr: None,
        }
    }

    #[test]
    fn keeps_last_n_per_request() {
        let store = ResponseStore::with_history(2);
        let a = RequestId::new("a").unwrap();
        let b = RequestId::new("b").unwrap();
        let first = store.insert("w", Some(a.clone()), resp(1));
        let other = store.insert("w", Some(b.clone()), resp(9));
        store.insert("w", Some(a.clone()), resp(2));
        let last = store.insert("w", Some(a.clone()), resp(3));
        assert!(store.get(&first).is_none(), "evicted");
        assert!(store.get(&other).is_some(), "other request untouched");
        assert_eq!(store.len(), 3);
        assert_eq!(store.latest_for("w", &a).unwrap().id, last);
        let statuses: Vec<u16> = store
            .history("w", Some(&a))
            .iter()
            .map(|r| r.http.status)
            .collect();
        assert_eq!(statuses, [3, 2]);
        assert!(store.latest_for("other", &a).is_none());
        assert_eq!(store.latest_in_workspace("w").unwrap().id, last);
    }

    #[test]
    fn ids_are_time_ordered() {
        let store = ResponseStore::new();
        let ids: Vec<ResponseId> = (0..50).map(|i| store.insert("w", None, resp(i))).collect();
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted);
        assert!(ids.iter().all(|id| id.as_str().len() == 36));
    }
}
