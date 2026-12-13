//! Bounded, request-local expansion of Cloud Identity group invitations.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use openidconnect::AccessToken;
use openidconnect::reqwest;
use schisaciaccole_core::api::{Attendee, Meeting, ResponseStatus};
use schisaciaccole_core::attendee::{
    GroupExpansion, GroupExpansionOutcome, GroupMember, merge_group_attendees,
};
use serde::Deserialize;
use tokio::sync::{Mutex, OnceCell, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::app::AppState;
use crate::config::GOOGLE_GROUPS_SCOPE;
use crate::error::ApiFailure;
use crate::meetings::access_token_with_refresh_status;
use crate::store;

const TOTAL_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_REQUESTS: usize = 64;
const MAX_CONCURRENCY: usize = 8;
const MAX_DEPTH: usize = 8;
const MAX_PAGES: usize = 10;
const MAX_RECORDS: usize = 5_000;
const MAX_BODY_BYTES: usize = 2_000_000;
const LOOKUP_FIELDS: &str = "name";
const MEMBERSHIPS_FIELDS: &str = "nextPageToken,memberships(preferredMemberKey(id,namespace),type)";

/// An intentionally opaque failure: response bodies, URLs and member identities
/// never enter errors or logs. Every failure keeps the original invitation.
#[derive(Clone, Copy, Debug)]
struct Incomplete;

#[derive(Deserialize)]
struct Lookup {
    name: String,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Member {
    preferred_member_key: MemberKey,
    #[serde(rename = "type", default)]
    kind: String,
}

#[derive(Clone, Deserialize)]
struct MemberKey {
    id: String,
    #[serde(default)]
    namespace: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MembershipPage {
    #[serde(default)]
    memberships: Vec<Member>,
    next_page_token: Option<String>,
}

type LookupCell = Arc<OnceCell<Result<Option<String>, Incomplete>>>;
type MembershipCell = Arc<OnceCell<Result<Vec<Member>, Incomplete>>>;
type ExpansionResult = Result<Option<Vec<GroupMember>>, Incomplete>;

/// A resolver belongs to exactly one authenticated HTTP request. Completed
/// network results are reused across its meetings, including failed lookups.
struct Resolver {
    http: reqwest::Client,
    base_url: String,
    token: AccessToken,
    deadline: Instant,
    concurrency: Semaphore,
    requests: AtomicUsize,
    records: AtomicUsize,
    staged_leaves: AtomicUsize,
    lookups: Mutex<HashMap<String, LookupCell>>,
    memberships: Mutex<HashMap<String, MembershipCell>>,
}

impl Resolver {
    fn new(http: &reqwest::Client, base_url: &str, token: AccessToken) -> Self {
        Self {
            http: http.clone(),
            base_url: base_url.to_string(),
            token,
            deadline: Instant::now() + TOTAL_TIMEOUT,
            concurrency: Semaphore::new(MAX_CONCURRENCY),
            requests: AtomicUsize::new(0),
            records: AtomicUsize::new(0),
            staged_leaves: AtomicUsize::new(0),
            lookups: Mutex::new(HashMap::new()),
            memberships: Mutex::new(HashMap::new()),
        }
    }

    /// Expands unique root addresses concurrently within the shared deadline.
    /// Roots unfinished at the deadline, including unstarted roots, are absent.
    /// Failed or cancelled tasks are also absent and stay incomplete at merge.
    async fn expand_roots(
        self: &Arc<Self>,
        emails: Vec<String>,
    ) -> HashMap<String, ExpansionResult> {
        let mut emails = emails.into_iter();
        let mut tasks = JoinSet::new();
        let mut results = HashMap::new();
        loop {
            while tasks.len() < MAX_CONCURRENCY && Instant::now() < self.deadline {
                let Some(email) = emails.next() else {
                    break;
                };
                let resolver = Arc::clone(self);
                tasks.spawn(async move {
                    let result = timeout_at(resolver.deadline, async {
                        let _permit = resolver
                            .concurrency
                            .acquire()
                            .await
                            .map_err(|_| Incomplete)?;
                        resolver.expand(&email).await
                    })
                    .await
                    .map_err(|_| Incomplete)
                    .and_then(|result| result);
                    (email.trim().to_ascii_lowercase(), result)
                });
            }
            if tasks.is_empty() {
                break;
            }
            match timeout_at(self.deadline, tasks.join_next()).await {
                Ok(Some(Ok((email, result)))) => {
                    results.insert(email, result);
                }
                Ok(Some(Err(_))) => {}
                _ => break,
            }
        }
        results
    }

    /// Expands a whole root privately. A cycle or any incomplete descendant
    /// discards all leaves; empty groups successfully produce no people.
    ///
    /// Returns `Ok(None)` when Cloud Identity shows no group for the root itself
    /// (see [`Resolver::fetch`]): the invitation stays a direct attendee. The
    /// same answer for a nested member of unknown type is still incomplete.
    ///
    /// # Errors
    ///
    /// Returns `Incomplete` on provider failure, invalid members, cycles,
    /// excessive depth, an expired deadline or exhausted request/record budgets.
    async fn expand(&self, email: &str) -> ExpansionResult {
        let mut leaves = Vec::new();
        let mut pending = vec![(email.to_string(), 0, HashSet::new())];
        let mut visited = HashSet::new();
        while let Some((email, depth, mut ancestors)) = pending.pop() {
            if depth >= MAX_DEPTH || Instant::now() >= self.deadline {
                return Err(Incomplete);
            }
            let group = match self.lookup(&email).await? {
                Some(group) => group,
                None if depth == 0 => return Ok(None),
                None => return Err(Incomplete),
            };
            if !ancestors.insert(group.clone()) {
                return Err(Incomplete);
            }
            if !visited.insert(group.clone()) {
                continue;
            }
            let members = self.members(&group).await?;
            for member in members {
                if !member.preferred_member_key.namespace.is_empty()
                    || !valid_email(&member.preferred_member_key.id)
                {
                    return Err(Incomplete);
                }
                if member.kind == "USER" {
                    reserve(&self.staged_leaves, 1, MAX_RECORDS)?;
                    leaves.push(GroupMember {
                        email: member.preferred_member_key.id,
                        name: None,
                    });
                } else {
                    pending.push((member.preferred_member_key.id, depth + 1, ancestors.clone()));
                }
            }
        }
        Ok(Some(leaves))
    }

    /// Looks up the group resource name of an address. `Ok(None)` means Cloud
    /// Identity does not show a group for it (404 or plain 403).
    ///
    /// # Errors
    ///
    /// Returns an opaque failure for invalid addresses or failed requests.
    async fn lookup(&self, email: &str) -> Result<Option<String>, Incomplete> {
        let key = email.trim().to_ascii_lowercase();
        let cell = {
            let mut lookups = self.lookups.lock().await;
            Arc::clone(lookups.entry(key).or_default())
        };
        cell.get_or_init(|| self.lookup_uncached(email))
            .await
            .clone()
    }

    async fn lookup_uncached(&self, email: &str) -> Result<Option<String>, Incomplete> {
        if !valid_email(email) {
            return Err(Incomplete);
        }
        let url = endpoint(&self.base_url, &["groups:lookup"])?;
        let Some(lookup) = self
            .fetch::<Lookup>(url, &[("groupKey.id", email), ("fields", LOOKUP_FIELDS)])
            .await?
        else {
            return Ok(None);
        };
        if !valid_group_name(&lookup.name) {
            return Err(Incomplete);
        }
        Ok(Some(lookup.name))
    }

    /// Loads all pages of one group once, including failures.
    ///
    /// # Errors
    ///
    /// Returns an opaque failure on invalid responses, pagination limits or
    /// exhausted request/record budgets; partial pages are never returned.
    async fn members(&self, group: &str) -> Result<Vec<Member>, Incomplete> {
        let cell = {
            let mut memberships = self.memberships.lock().await;
            Arc::clone(memberships.entry(group.to_string()).or_default())
        };
        cell.get_or_init(|| self.members_uncached(group))
            .await
            .clone()
    }

    async fn members_uncached(&self, group: &str) -> Result<Vec<Member>, Incomplete> {
        let Some(id) = group.strip_prefix("groups/") else {
            return Err(Incomplete);
        };
        let url = endpoint(&self.base_url, &["groups", id, "memberships"])?;
        let mut members = Vec::new();
        let mut token: Option<String> = None;
        let mut tokens = HashSet::new();
        for _ in 0..MAX_PAGES {
            let mut query = vec![
                ("view", "FULL"),
                ("pageSize", "500"),
                ("fields", MEMBERSHIPS_FIELDS),
            ];
            if let Some(token) = token.as_deref() {
                query.push(("pageToken", token));
            }
            let Some(page) = self.fetch::<MembershipPage>(url.clone(), &query).await? else {
                return Err(Incomplete);
            };
            reserve(&self.records, page.memberships.len(), MAX_RECORDS)?;
            members.extend(page.memberships);
            match page.next_page_token.filter(|token| !token.is_empty()) {
                None => return Ok(members),
                Some(next) => {
                    if !tokens.insert(next.clone()) {
                        return Err(Incomplete);
                    }
                    token = Some(next);
                }
            }
        }
        Err(Incomplete)
    }

    /// Bounds sending and body reads together. A 404, or a 403 that is a plain
    /// `PERMISSION_DENIED` (see [`is_plain_permission_denied`]), gives
    /// `Ok(None)`: Cloud Identity answers so for people, missing groups and
    /// groups the caller cannot see alike. Every other non-success status and
    /// invalid JSON are indistinguishable to callers and never expose provider
    /// content.
    ///
    /// # Errors
    ///
    /// Returns `Incomplete` on exhausted budgets, timeout, transport failure,
    /// oversized bodies or any response other than the cases above.
    async fn fetch<T: serde::de::DeserializeOwned>(
        &self,
        url: reqwest::Url,
        query: &[(&str, &str)],
    ) -> Result<Option<T>, Incomplete> {
        if Instant::now() >= self.deadline {
            return Err(Incomplete);
        }
        reserve(&self.requests, 1, MAX_REQUESTS)?;
        let request_deadline = self.deadline.min(Instant::now() + REQUEST_TIMEOUT);
        timeout_at(request_deadline, async {
            let mut response = self
                .http
                .get(url)
                .bearer_auth(self.token.secret())
                .query(query)
                .send()
                .await
                .map_err(|_| Incomplete)?;
            let status = response.status();
            if status == reqwest::StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !status.is_success() && status != reqwest::StatusCode::FORBIDDEN {
                return Err(Incomplete);
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|_| Incomplete)? {
                if bytes.len() + chunk.len() > MAX_BODY_BYTES {
                    return Err(Incomplete);
                }
                bytes.extend_from_slice(&chunk);
            }
            if status == reqwest::StatusCode::FORBIDDEN {
                return if is_plain_permission_denied(&bytes) {
                    Ok(None)
                } else {
                    Err(Incomplete)
                };
            }
            serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| Incomplete)
        })
        .await
        .map_err(|_| Incomplete)?
    }
}

/// Resolves every invitation in `meetings` with one shared five-second budget.
/// Missing group consent leaves Calendar meetings usable and explicitly marks
/// reauthorization; permission/API failures merely mark resolution incomplete.
/// Only attendees that could be groups are looked up (see `needs_lookup`), and
/// an address Cloud Identity does not know (404) stays a direct attendee, so a
/// meeting of people only is never marked incomplete.
///
/// # Errors
///
/// Returns database failures when reading identity or grants. Token failures are
/// treated as incomplete expansion so successful Calendar data remains usable.
pub(crate) async fn resolve_meetings(
    state: &AppState,
    user_id: Uuid,
    meetings: &mut [Meeting],
) -> Result<(), ApiFailure> {
    let deadline = Instant::now() + TOTAL_TIMEOUT;
    if !meetings.iter().any(has_lookup_candidates) {
        return Ok(());
    }
    let loaded = timeout_at(deadline, store::user_google_grant(&state.pool, user_id)).await;
    let user = match loaded {
        Ok(result) => result?.ok_or(ApiFailure::Unauthorized)?,
        Err(_) => {
            for meeting in meetings
                .iter_mut()
                .filter(|meeting| has_lookup_candidates(meeting))
            {
                mark_incomplete(meeting, "", false);
            }
            return Ok(());
        }
    };
    let granted = user.scopes.as_deref().is_some_and(|scopes| {
        scopes
            .split_whitespace()
            .any(|scope| scope == GOOGLE_GROUPS_SCOPE)
    });
    if !granted {
        for meeting in meetings
            .iter_mut()
            .filter(|meeting| has_lookup_candidates(meeting))
        {
            mark_incomplete(meeting, &user.email, true);
        }
        return Ok(());
    }
    let token = timeout_at(deadline, access_token_with_refresh_status(state, user_id)).await;
    let Ok(Ok((token, refreshed))) = token else {
        for meeting in meetings
            .iter_mut()
            .filter(|meeting| has_lookup_candidates(meeting))
        {
            mark_incomplete(meeting, &user.email, false);
        }
        return Ok(());
    };
    if refreshed {
        let credentials =
            timeout_at(deadline, store::google_credentials(&state.pool, user_id)).await;
        let reauthorization_required = match credentials {
            Ok(Ok(credentials)) => !credentials.is_some_and(|credentials| {
                credentials
                    .scopes
                    .split_whitespace()
                    .any(|scope| scope == GOOGLE_GROUPS_SCOPE)
            }),
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => {
                for meeting in meetings
                    .iter_mut()
                    .filter(|meeting| has_lookup_candidates(meeting))
                {
                    mark_incomplete(meeting, &user.email, false);
                }
                return Ok(());
            }
        };
        if reauthorization_required {
            for meeting in meetings
                .iter_mut()
                .filter(|meeting| has_lookup_candidates(meeting))
            {
                mark_incomplete(meeting, &user.email, true);
            }
            return Ok(());
        }
    }
    let mut resolver = Resolver::new(
        state.google.http(),
        &state.config.google_groups_base_url,
        token,
    );
    resolver.deadline = deadline;
    let resolver = Arc::new(resolver);
    let mut roots = Vec::new();
    let mut seen = HashSet::new();
    for meeting in meetings.iter() {
        for attendee in meeting
            .attendees
            .iter()
            .filter(|attendee| needs_lookup(attendee))
        {
            if seen.insert(attendee.email.trim().to_ascii_lowercase()) {
                roots.push(attendee.email.clone());
            }
        }
    }
    let results = resolver.expand_roots(roots).await;
    let mut used = HashSet::new();
    for meeting in meetings {
        let mut expansions = Vec::with_capacity(meeting.attendees.len());
        for attendee in meeting
            .attendees
            .iter()
            .filter(|attendee| needs_lookup(attendee))
        {
            let key = attendee.email.trim().to_ascii_lowercase();
            let outcome = match results.get(&key) {
                Some(Ok(Some(members))) => {
                    if used.insert(key)
                        || reserve(&resolver.staged_leaves, members.len(), MAX_RECORDS).is_ok()
                    {
                        GroupExpansionOutcome::Complete(members.clone())
                    } else {
                        GroupExpansionOutcome::Incomplete {
                            reauthorization_required: false,
                        }
                    }
                }
                Some(Ok(None)) => continue,
                _ => GroupExpansionOutcome::Incomplete {
                    reauthorization_required: false,
                },
            };
            expansions.push(GroupExpansion {
                email: attendee.email.clone(),
                outcome,
            });
        }
        let resolved = merge_group_attendees(&meeting.attendees, &expansions, &user.email);
        meeting.attendees = resolved.attendees;
        meeting.participant_resolution = resolved.resolution;
    }
    Ok(())
}

/// Reserves budget without ever exceeding `limit`, including concurrent calls.
/// Zero work is accepted even at the limit.
///
/// # Errors
///
/// Returns `Incomplete` if adding `amount` overflows or would exceed the limit.
fn reserve(counter: &AtomicUsize, amount: usize, limit: usize) -> Result<(), Incomplete> {
    let mut current = counter.load(Ordering::Acquire);
    loop {
        let next = current
            .checked_add(amount)
            .filter(|next| *next <= limit)
            .ok_or(Incomplete)?;
        match counter.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Ok(()),
            Err(observed) => current = observed,
        }
    }
}

#[derive(Deserialize)]
struct ErrorBody {
    error: ErrorStatus,
}

#[derive(Deserialize)]
struct ErrorStatus {
    #[serde(default)]
    status: String,
    #[serde(default)]
    details: Vec<serde_json::Value>,
}

/// True when a 403 body is a bare `PERMISSION_DENIED` without details. Cloud
/// Identity answers so for people, missing groups and groups the caller cannot
/// see. A disabled API or a token without the groups scope adds an `ErrorInfo`
/// detail with a reason, so those, like any unparseable body, return false.
fn is_plain_permission_denied(body: &[u8]) -> bool {
    match serde_json::from_slice::<ErrorBody>(body) {
        Ok(body) => body.error.status == "PERMISSION_DENIED" && body.error.details.is_empty(),
        Err(_) => false,
    }
}

/// True when `attendee` could be a group invitation. A group cannot answer an
/// invitation, so the signed-in user and anyone who accepted, declined or
/// answered maybe is a person and needs no Cloud Identity lookup.
fn needs_lookup(attendee: &Attendee) -> bool {
    !attendee.is_self && attendee.response == ResponseStatus::NeedsAction
}

/// True when at least one attendee of `meeting` needs a group lookup.
fn has_lookup_candidates(meeting: &Meeting) -> bool {
    meeting.attendees.iter().any(needs_lookup)
}

fn mark_incomplete(meeting: &mut Meeting, email: &str, reauthorization_required: bool) {
    let resolved = merge_group_attendees(&meeting.attendees, &[], email);
    meeting.attendees = resolved.attendees;
    meeting.participant_resolution.incomplete = true;
    meeting.participant_resolution.reauthorization_required = reauthorization_required;
}

fn valid_email(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && !email
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
}

fn valid_group_name(name: &str) -> bool {
    name.strip_prefix("groups/").is_some_and(|id| {
        !id.is_empty()
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    })
}

fn endpoint(base_url: &str, segments: &[&str]) -> Result<reqwest::Url, Incomplete> {
    let mut url = reqwest::Url::parse(base_url).map_err(|_| Incomplete)?;
    url.path_segments_mut()
        .map_err(|_| Incomplete)?
        .pop_if_empty()
        .extend(segments);
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn lookup(server: &MockServer, email: &str, id: &str) {
        Mock::given(method("GET"))
            .and(path("/groups:lookup"))
            .and(query_param("groupKey.id", email))
            .and(query_param("fields", "name"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"name": format!("groups/{id}")})),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    async fn members(server: &MockServer, id: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(format!("/groups/{id}/memberships")))
            .and(query_param("view", "FULL"))
            .and(query_param(
                "fields",
                "nextPageToken,memberships(preferredMemberKey(id,namespace),type)",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(server)
            .await;
    }

    fn user(email: &str) -> Value {
        json!({"preferredMemberKey": {"id": email}, "type": "USER"})
    }

    fn group(email: &str) -> Value {
        json!({"preferredMemberKey": {"id": email}, "type": "GROUP"})
    }

    #[tokio::test]
    async fn follows_pages_and_trusts_explicit_user_members() {
        let server = MockServer::start().await;
        lookup(&server, "team@example.com", "team").await;
        Mock::given(method("GET"))
            .and(path("/groups/team/memberships"))
            .and(query_param("view", "FULL"))
            .and(query_param(
                "fields",
                "nextPageToken,memberships(preferredMemberKey(id,namespace),type)",
            ))
            .and(query_param_is_missing("pageToken"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"memberships":[user("ada@example.com")], "nextPageToken":"two"}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/groups/team/memberships"))
            .and(query_param("pageToken", "two"))
            .and(query_param(
                "fields",
                "nextPageToken,memberships(preferredMemberKey(id,namespace),type)",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"memberships":[user("bob@example.com")]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        let leaves = resolver.expand("team@example.com").await.unwrap().unwrap();
        assert_eq!(leaves.len(), 2);
        assert_eq!(resolver.requests.load(Ordering::Acquire), 3);
    }

    #[tokio::test]
    async fn delayed_roots_expand_concurrently_and_singleflight_shared_descendants() {
        let server = MockServer::start().await;
        let mut roots = Vec::new();
        for id in ["one", "two", "three", "four"] {
            let email = format!("{id}@example.com");
            Mock::given(method("GET"))
                .and(path("/groups:lookup"))
                .and(query_param("groupKey.id", &email))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_delay(Duration::from_millis(400))
                        .set_body_json(json!({"name":format!("groups/{id}")})),
                )
                .expect(1)
                .mount(&server)
                .await;
            members(
                &server,
                id,
                json!({"memberships":[group("shared@example.com")]}),
            )
            .await;
            roots.push(email);
        }
        Mock::given(method("GET"))
            .and(path("/groups:lookup"))
            .and(query_param("groupKey.id", "shared@example.com"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(100))
                    .set_body_json(json!({"name":"groups/shared"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/groups/shared/memberships"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(100))
                    .set_body_json(json!({"memberships":[user("ada@example.com")]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let resolver = Arc::new(Resolver::new(
            &reqwest::Client::new(),
            &server.uri(),
            AccessToken::new("secret".into()),
        ));

        let started = Instant::now();
        let results = resolver.expand_roots(roots).await;

        assert!(started.elapsed() < Duration::from_millis(1300));
        assert_eq!(results.len(), 4);
        for result in results.values() {
            let leaves = result.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(leaves.len(), 1);
            assert_eq!(leaves[0].email, "ada@example.com");
        }
        assert_eq!(resolver.requests.load(Ordering::Acquire), 10);
        assert_eq!(resolver.records.load(Ordering::Acquire), 5);
        assert_eq!(resolver.staged_leaves.load(Ordering::Acquire), 4);
    }

    #[tokio::test]
    async fn concurrent_roots_cannot_exceed_shared_request_budget() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/groups:lookup"))
            .respond_with(ResponseTemplate::new(404).set_delay(Duration::from_millis(20)))
            .expect(2)
            .mount(&server)
            .await;
        let resolver = Arc::new(Resolver::new(
            &reqwest::Client::new(),
            &server.uri(),
            AccessToken::new("secret".into()),
        ));
        resolver.requests.store(MAX_REQUESTS - 2, Ordering::Release);

        let roots = (0..MAX_CONCURRENCY)
            .map(|id| format!("root{id}@example.com"))
            .collect();
        let results = resolver.expand_roots(roots).await;

        assert_eq!(resolver.requests.load(Ordering::Acquire), MAX_REQUESTS);
        assert_eq!(
            results
                .values()
                .filter(|result| matches!(result, Ok(None)))
                .count(),
            2
        );
        assert_eq!(
            results.values().filter(|result| result.is_err()).count(),
            MAX_CONCURRENCY - 2
        );
    }

    #[tokio::test]
    async fn concurrent_roots_cannot_exceed_record_or_staged_leaf_budgets() {
        for exhausted_records in [true, false] {
            let server = MockServer::start().await;
            let mut roots = Vec::new();
            for id in ["one", "two"] {
                let email = format!("{id}@example.com");
                lookup(&server, &email, id).await;
                members(
                    &server,
                    id,
                    json!({"memberships":[user("ada@example.com")]}),
                )
                .await;
                roots.push(email);
            }
            let resolver = Arc::new(Resolver::new(
                &reqwest::Client::new(),
                &server.uri(),
                AccessToken::new("secret".into()),
            ));
            let counter = if exhausted_records {
                &resolver.records
            } else {
                &resolver.staged_leaves
            };
            counter.store(MAX_RECORDS - 1, Ordering::Release);

            let results = resolver.expand_roots(roots).await;

            assert_eq!(counter.load(Ordering::Acquire), MAX_RECORDS);
            assert_eq!(results.values().filter(|result| result.is_ok()).count(), 1);
            assert_eq!(results.values().filter(|result| result.is_err()).count(), 1);
        }
    }

    #[tokio::test]
    async fn nested_and_shared_groups_reuse_only_request_local_network_results() {
        let server = MockServer::start().await;
        lookup(&server, "team@example.com", "team").await;
        lookup(&server, "shared@example.com", "shared").await;
        members(
            &server,
            "team",
            json!({"memberships":[group("shared@example.com")]}),
        )
        .await;
        members(
            &server,
            "shared",
            json!({"memberships":[user("ada@example.com")]}),
        )
        .await;
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        assert_eq!(
            resolver
                .expand("team@example.com")
                .await
                .unwrap()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            resolver
                .expand("shared@example.com")
                .await
                .unwrap()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(resolver.requests.load(Ordering::Acquire), 4);
    }

    #[tokio::test]
    async fn cycles_discard_all_staged_people() {
        let server = MockServer::start().await;
        lookup(&server, "team@example.com", "team").await;
        members(
            &server,
            "team",
            json!({"memberships":[user("ada@example.com"),group("team@example.com")]}),
        )
        .await;
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        assert!(resolver.expand("team@example.com").await.is_err());
    }

    #[tokio::test]
    async fn unknown_members_require_lookup_and_404_is_incomplete() {
        let server = MockServer::start().await;
        lookup(&server, "team@example.com", "team").await;
        members(
            &server,
            "team",
            json!({"memberships":[{"preferredMemberKey":{"id":"unknown@example.com"}}]}),
        )
        .await;
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        assert!(resolver.expand("team@example.com").await.is_err());
        assert_eq!(resolver.requests.load(Ordering::Acquire), 3);
    }

    #[tokio::test]
    async fn empty_group_is_a_complete_empty_expansion() {
        let server = MockServer::start().await;
        lookup(&server, "team@example.com", "team").await;
        members(&server, "team", json!({})).await;
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        assert!(
            resolver
                .expand("team@example.com")
                .await
                .unwrap()
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn repeated_page_token_rolls_back_previous_page() {
        let server = MockServer::start().await;
        lookup(&server, "team@example.com", "team").await;
        Mock::given(method("GET"))
            .and(path("/groups/team/memberships"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"memberships":[user("ada@example.com")],"nextPageToken":"repeat"}),
            ))
            .expect(2)
            .mount(&server)
            .await;
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        assert!(resolver.expand("team@example.com").await.is_err());
        assert_eq!(resolver.requests.load(Ordering::Acquire), 3);
    }

    #[tokio::test]
    async fn provider_failures_are_opaque_and_memoized() {
        for status in [401, 403, 429, 500, 503] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/groups:lookup"))
                .respond_with(
                    ResponseTemplate::new(status).set_body_string("private email and token"),
                )
                .expect(1)
                .mount(&server)
                .await;
            let http = reqwest::Client::new();
            let base_url = server.uri();
            let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
            assert!(resolver.expand("team@example.com").await.is_err());
            assert!(resolver.expand("team@example.com").await.is_err());
            assert_eq!(resolver.requests.load(Ordering::Acquire), 1);
        }
    }

    #[tokio::test]
    async fn invalid_json_resource_paths_and_members_fail_conservatively() {
        for body in [
            json!({"name":"groups/../secret"}),
            json!({"name":"groups/id/other"}),
            json!({"name":42}),
            json!({}),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/groups:lookup"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
            let http = reqwest::Client::new();
            let base_url = server.uri();
            let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
            assert!(resolver.expand("team@example.com").await.is_err());
            assert_eq!(resolver.requests.load(Ordering::Acquire), 1);
        }
        for member in [
            json!({"preferredMemberKey":{"id":"not-email"},"type":"USER"}),
            json!({"preferredMemberKey":{"id":"ada@example.com","namespace":"external"},"type":"USER"}),
            json!({"type":"USER"}),
        ] {
            let server = MockServer::start().await;
            lookup(&server, "team@example.com", "team").await;
            members(&server, "team", json!({"memberships":[member]})).await;
            let http = reqwest::Client::new();
            let base_url = server.uri();
            let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
            assert!(resolver.expand("team@example.com").await.is_err());
        }
    }

    #[tokio::test]
    async fn request_and_record_budgets_block_further_network_work() {
        let server = MockServer::start().await;
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        resolver.requests.store(MAX_REQUESTS, Ordering::Release);
        assert!(resolver.expand("team@example.com").await.is_err());
        assert_eq!(resolver.requests.load(Ordering::Acquire), MAX_REQUESTS);
        assert!(server.received_requests().await.unwrap().is_empty());

        resolver.requests.store(0, Ordering::Release);
        resolver.records.store(MAX_RECORDS, Ordering::Release);
        lookup(&server, "records@example.com", "records").await;
        members(
            &server,
            "records",
            json!({"memberships":[user("ada@example.com")]}),
        )
        .await;
        assert!(resolver.expand("records@example.com").await.is_err());
    }

    #[tokio::test]
    async fn nesting_limit_does_not_publish_any_leaf() {
        let server = MockServer::start().await;
        for index in 0..MAX_DEPTH {
            lookup(
                &server,
                &format!("team{index}@example.com"),
                &format!("team{index}"),
            )
            .await;
            members(&server, &format!("team{index}"), json!({"memberships":[user("ada@example.com"),group(&format!("team{}@example.com",index+1))]})).await;
        }
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        assert!(resolver.expand("team0@example.com").await.is_err());
        assert_eq!(resolver.requests.load(Ordering::Acquire), MAX_DEPTH * 2);
    }

    #[tokio::test]
    async fn page_limit_rejects_an_unfinished_group() {
        let server = MockServer::start().await;
        lookup(&server, "team@example.com", "team").await;
        for index in 0..MAX_PAGES {
            let mock = Mock::given(method("GET")).and(path("/groups/team/memberships"));
            let mock = if index == 0 {
                mock.and(query_param_is_missing("pageToken"))
            } else {
                mock.and(query_param("pageToken", index.to_string()))
            };
            mock.respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"nextPageToken":(index+1).to_string()})),
            )
            .expect(1)
            .mount(&server)
            .await;
        }
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        assert!(resolver.expand("team@example.com").await.is_err());
        assert_eq!(resolver.requests.load(Ordering::Acquire), MAX_PAGES + 1);
    }

    #[tokio::test]
    async fn authenticated_requests_do_not_share_lookup_or_membership_results() {
        use wiremock::matchers::header;
        let server = MockServer::start().await;
        for (token, email) in [("user-a", "ada@example.com"), ("user-b", "bob@example.com")] {
            Mock::given(method("GET"))
                .and(path("/groups:lookup"))
                .and(header("authorization", format!("Bearer {token}")))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"name":"groups/team"})),
                )
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/groups/team/memberships"))
                .and(header("authorization", format!("Bearer {token}")))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"memberships":[user(email)]})),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        let http = reqwest::Client::new();
        let base_url = server.uri();
        for (token, email) in [("user-a", "ada@example.com"), ("user-b", "bob@example.com")] {
            let resolver = Resolver::new(&http, &base_url, AccessToken::new(token.into()));
            let leaves = resolver.expand("team@example.com").await.unwrap().unwrap();
            assert_eq!(leaves.len(), 1);
            assert_eq!(leaves[0].email, email);
        }
    }

    #[tokio::test]
    async fn oversized_and_unparseable_responses_fail_without_provider_details() {
        for body in ["{".to_string(), "x".repeat(MAX_BODY_BYTES + 1)] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/groups:lookup"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .expect(1)
                .mount(&server)
                .await;
            let http = reqwest::Client::new();
            let base_url = server.uri();
            let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
            let error = resolver.expand("team@example.com").await.unwrap_err();
            assert_eq!(format!("{error:?}"), "Incomplete");
        }
    }

    #[tokio::test]
    async fn an_oversized_membership_page_cannot_publish_partial_members() {
        let server = MockServer::start().await;
        lookup(&server, "team@example.com", "team").await;
        let people: Vec<_> = (0..=MAX_RECORDS)
            .map(|index| user(&format!("person{index}@example.com")))
            .collect();
        members(&server, "team", json!({"memberships": people})).await;
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        assert!(resolver.expand("team@example.com").await.is_err());
        assert_eq!(resolver.staged_leaves.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn request_timeout_applies_before_the_shared_deadline() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/groups:lookup"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(REQUEST_TIMEOUT + Duration::from_secs(1))
                    .set_body_json(json!({"name":"groups/team"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        let started = Instant::now();
        assert!(resolver.expand("team@example.com").await.is_err());
        assert!(started.elapsed() < TOTAL_TIMEOUT);
        assert!(Instant::now() < resolver.deadline);
    }

    #[tokio::test]
    async fn cached_memberships_still_consume_the_shared_staged_leaf_budget() {
        let server = MockServer::start().await;
        lookup(&server, "team@example.com", "team").await;
        members(
            &server,
            "team",
            json!({"memberships":[user("ada@example.com")]}),
        )
        .await;
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        assert_eq!(
            resolver
                .expand("team@example.com")
                .await
                .unwrap()
                .unwrap()
                .len(),
            1
        );
        resolver.staged_leaves.store(MAX_RECORDS, Ordering::Release);
        assert!(resolver.expand("team@example.com").await.is_err());
        assert_eq!(resolver.requests.load(Ordering::Acquire), 2);
        assert_eq!(resolver.records.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn shared_deadline_and_per_request_timeout_bound_slow_responses() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/groups:lookup"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(200))
                    .set_body_json(json!({"name":"groups/team"})),
            )
            .mount(&server)
            .await;
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        let mut resolver = resolver;
        resolver.deadline = Instant::now() + Duration::from_millis(25);
        let started = Instant::now();
        assert!(resolver.expand("team@example.com").await.is_err());
        assert!(started.elapsed() < Duration::from_millis(180));
        assert!(resolver.expand("other@example.com").await.is_err());
        assert_eq!(resolver.requests.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn root_unknown_to_cloud_identity_is_not_a_group_and_is_memoized() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/groups:lookup"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        assert!(resolver.expand("ada@example.com").await.unwrap().is_none());
        assert!(resolver.expand("ada@example.com").await.unwrap().is_none());
        assert_eq!(resolver.requests.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn nested_group_member_unknown_to_cloud_identity_is_incomplete() {
        let server = MockServer::start().await;
        lookup(&server, "team@example.com", "team").await;
        members(
            &server,
            "team",
            json!({"memberships":[group("gone@example.com")]}),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/groups:lookup"))
            .and(query_param("groupKey.id", "gone@example.com"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        assert!(resolver.expand("team@example.com").await.is_err());
    }

    fn permission_denied(details: Value) -> Value {
        json!({"error":{"code":403,"message":"The caller does not have permission","status":"PERMISSION_DENIED","details":details}})
    }

    #[tokio::test]
    async fn root_plain_permission_denied_is_not_a_group() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/groups:lookup"))
            .respond_with(ResponseTemplate::new(403).set_body_json(permission_denied(json!([]))))
            .expect(1)
            .mount(&server)
            .await;
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        assert!(resolver.expand("ada@example.com").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn root_permission_denied_with_a_reason_is_incomplete() {
        let server = MockServer::start().await;
        let details = json!([{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"SERVICE_DISABLED"}]);
        Mock::given(method("GET"))
            .and(path("/groups:lookup"))
            .respond_with(ResponseTemplate::new(403).set_body_json(permission_denied(details)))
            .expect(1)
            .mount(&server)
            .await;
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        assert!(resolver.expand("ada@example.com").await.is_err());
    }

    #[tokio::test]
    async fn plain_permission_denied_on_memberships_is_incomplete() {
        let server = MockServer::start().await;
        lookup(&server, "team@example.com", "team").await;
        Mock::given(method("GET"))
            .and(path("/groups/team/memberships"))
            .respond_with(ResponseTemplate::new(403).set_body_json(permission_denied(json!([]))))
            .expect(1)
            .mount(&server)
            .await;
        let http = reqwest::Client::new();
        let base_url = server.uri();
        let resolver = Resolver::new(&http, &base_url, AccessToken::new("secret".into()));
        assert!(resolver.expand("team@example.com").await.is_err());
    }

    #[test]
    fn bare_permission_denied_body_is_plain() {
        let body = permission_denied(json!([])).to_string();
        assert!(is_plain_permission_denied(body.as_bytes()));
    }

    #[test]
    fn permission_denied_without_details_field_is_plain() {
        let body = json!({"error":{"code":403,"status":"PERMISSION_DENIED"}}).to_string();
        assert!(is_plain_permission_denied(body.as_bytes()));
    }

    #[test]
    fn permission_denied_with_details_is_not_plain() {
        let body =
            permission_denied(json!([{"reason":"ACCESS_TOKEN_SCOPE_INSUFFICIENT"}])).to_string();
        assert!(!is_plain_permission_denied(body.as_bytes()));
    }

    #[test]
    fn other_status_or_unparseable_body_is_not_plain() {
        let other = json!({"error":{"code":403,"status":"RESOURCE_EXHAUSTED"}}).to_string();
        assert!(!is_plain_permission_denied(other.as_bytes()));
        assert!(!is_plain_permission_denied(b"private email and token"));
    }

    fn attendee(is_self: bool, response: ResponseStatus) -> Attendee {
        Attendee {
            email: "ada@example.com".to_string(),
            name: String::new(),
            is_self,
            optional: false,
            response,
        }
    }

    #[test]
    fn attendee_without_an_answer_needs_lookup() {
        assert!(needs_lookup(&attendee(false, ResponseStatus::NeedsAction)));
    }

    #[test]
    fn attendee_who_answered_is_a_person() {
        for response in [
            ResponseStatus::Accepted,
            ResponseStatus::Declined,
            ResponseStatus::Tentative,
        ] {
            assert!(!needs_lookup(&attendee(false, response)));
        }
    }

    #[test]
    fn signed_in_user_is_never_looked_up() {
        assert!(!needs_lookup(&attendee(true, ResponseStatus::NeedsAction)));
    }
}
