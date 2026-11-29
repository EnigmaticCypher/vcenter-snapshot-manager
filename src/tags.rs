//! Minimal client for vSphere tags.
//!
//! Tags live in the vSphere Automation REST API (`/api/cis/tagging/...`, vCenter 7.0 U2+), not
//! in the VIM API that `vim_rs` wraps, so they need their own REST session. The session is
//! created with the same credentials and the same certificate-verification setting as the VIM
//! session, and is logged out on disconnect.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use miniserde::{Deserialize, Serialize, json};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

const SESSION_HEADER: &str = "vmware-api-session-id";
/// Objects per `list-attached-tags-on-objects` call.
const ASSOC_BATCH: usize = 500;
/// Parallel tag/category lookups.
const LOOKUP_PARALLELISM: usize = 8;

/// A tag attached to a VM.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VmTag {
    pub category: String,
    pub name: String,
}

/// Why a tagging API call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TagError {
    /// HTTP 401: the REST session has expired or was ended. Fresh credentials are needed.
    Unauthenticated,
    /// HTTP 404: the object no longer exists (e.g. a tag deleted while we were reading).
    NotFound,
    Other(String),
}

impl std::fmt::Display for TagError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TagError::Unauthenticated => f.write_str("REST session is no longer authenticated"),
            TagError::NotFound => f.write_str("not found"),
            TagError::Other(s) => f.write_str(s),
        }
    }
}

pub struct TagClient {
    http: reqwest::Client,
    base: String,
    session: String,
}

#[derive(Serialize)]
struct ObjectId {
    #[serde(rename = "type")]
    kind: String,
    id: String,
}

#[derive(Serialize)]
struct AttachedTagsRequest {
    object_ids: Vec<ObjectId>,
}

#[derive(Deserialize)]
struct ObjectRef {
    id: String,
}

#[derive(Deserialize)]
struct AttachedTags {
    object_id: ObjectRef,
    tag_ids: Vec<String>,
}

#[derive(Deserialize)]
struct TagModel {
    name: String,
    category_id: String,
}

#[derive(Deserialize)]
struct CategoryModel {
    name: String,
}

impl TagClient {
    /// Log in to the REST API. `insecure` must match the VIM session's setting.
    pub async fn login(host: &str, user: &str, password: &str, insecure: bool) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .danger_accept_invalid_certs(insecure)
            .danger_accept_invalid_hostnames(insecure)
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| format!("HTTP client: {e}"))?;
        let base = format!("https://{host}/api");
        let resp = http
            .post(format!("{base}/session"))
            .basic_auth(user, Some(password))
            .send()
            .await
            .map_err(|e| format!("REST login failed: {e}"))?;
        let status = resp.status();
        let body = resp.text().await.map_err(|e| format!("REST login failed: {e}"))?;
        if !status.is_success() {
            return Err(format!("REST login failed: HTTP {status}"));
        }
        // The body is a JSON string: "<session id>".
        let session: String = json::from_str(&body).map_err(|_| "REST login: unexpected response".to_string())?;
        Ok(Self { http, base, session })
    }

    pub async fn logout(&self) {
        let _ = self
            .http
            .delete(format!("{}/session", self.base))
            .header(SESSION_HEADER, &self.session)
            .timeout(Duration::from_secs(5))
            .send()
            .await;
    }

    async fn get_json<T: Deserialize>(&self, path: &str) -> Result<T, TagError> {
        let resp = self
            .http
            .get(format!("{}{path}", self.base))
            .header(SESSION_HEADER, &self.session)
            .send()
            .await
            .map_err(|e| TagError::Other(e.to_string()))?;
        read_json(resp).await
    }

    /// Tags attached to each of the given VMs (by managed object id, e.g. `vm-123`).
    pub async fn tags_for_vms(self: &Arc<Self>, vm_ids: &[String]) -> Result<HashMap<String, Vec<VmTag>>, TagError> {
        // 1) Which tag ids are attached to which VM.
        let mut attached: HashMap<String, Vec<String>> = HashMap::new();
        for chunk in vm_ids.chunks(ASSOC_BATCH) {
            let req = AttachedTagsRequest {
                object_ids: chunk
                    .iter()
                    .map(|id| ObjectId { kind: "VirtualMachine".into(), id: id.clone() })
                    .collect(),
            };
            let resp = self
                .http
                .post(format!("{}/cis/tagging/tag-association?action=list-attached-tags-on-objects", self.base))
                .header(SESSION_HEADER, &self.session)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(json::to_string(&req))
                .send()
                .await
                .map_err(|e| TagError::Other(e.to_string()))?;
            let list: Vec<AttachedTags> = read_json(resp).await?;
            for item in list {
                if !item.tag_ids.is_empty() {
                    attached.entry(item.object_id.id).or_default().extend(item.tag_ids);
                }
            }
        }

        // 2) Resolve the distinct tag ids, then their categories, to names.
        let tag_ids: HashSet<String> = attached.values().flatten().cloned().collect();
        let tags: HashMap<String, TagModel> =
            self.lookup_all(tag_ids, |id| format!("/cis/tagging/tag/{id}")).await?;
        let category_ids: HashSet<String> = tags.values().map(|t| t.category_id.clone()).collect();
        let categories: HashMap<String, CategoryModel> =
            self.lookup_all(category_ids, |id| format!("/cis/tagging/category/{id}")).await?;

        let mut out = HashMap::new();
        for (vm, ids) in attached {
            let mut list: Vec<VmTag> = ids
                .iter()
                .filter_map(|id| tags.get(id))
                .map(|t| VmTag {
                    category: categories.get(&t.category_id).map(|c| c.name.clone()).unwrap_or_default(),
                    name: t.name.clone(),
                })
                .collect();
            list.sort();
            list.dedup();
            out.insert(vm, list);
        }
        Ok(out)
    }

    /// GET each id concurrently. Ids that no longer exist (404, e.g. deleted meanwhile) are
    /// skipped. Any other failure fails the whole load: silently dropping a tag would make its
    /// VMs look untagged, and a search such as `-tag:keep` would then include them.
    async fn lookup_all<T: Deserialize + Send + 'static>(
        self: &Arc<Self>,
        ids: HashSet<String>,
        path: impl Fn(&str) -> String,
    ) -> Result<HashMap<String, T>, TagError> {
        let sem = Arc::new(Semaphore::new(LOOKUP_PARALLELISM));
        let mut set = JoinSet::new();
        for id in ids {
            let this = self.clone();
            let sem = sem.clone();
            let p = path(&id);
            set.spawn(async move {
                let _permit = sem.acquire_owned().await;
                (id, this.get_json::<T>(&p).await)
            });
        }
        let mut out = HashMap::new();
        while let Some(res) = set.join_next().await {
            match res {
                Ok((id, Ok(v))) => {
                    out.insert(id, v);
                }
                Ok((_, Err(TagError::NotFound))) => {}
                Ok((_, Err(e))) => return Err(e),
                Err(e) => return Err(TagError::Other(format!("lookup task failed: {e}"))),
            }
        }
        Ok(out)
    }
}

async fn read_json<T: Deserialize>(resp: reqwest::Response) -> Result<T, TagError> {
    let status = resp.status();
    let body = resp.text().await.map_err(|e| TagError::Other(e.to_string()))?;
    if let Some(e) = status_error(status) {
        return Err(e);
    }
    json::from_str(&body).map_err(|_| TagError::Other("unexpected response from tagging API".into()))
}

fn status_error(status: reqwest::StatusCode) -> Option<TagError> {
    match status.as_u16() {
        200..=299 => None,
        401 => Some(TagError::Unauthenticated),
        404 => Some(TagError::NotFound),
        _ => Some(TagError::Other(format!("HTTP {status}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_attached_tags_response() {
        let body = r#"[{"object_id":{"id":"vm-42","type":"VirtualMachine"},"tag_ids":["urn:a","urn:b"]},
                      {"object_id":{"id":"vm-7","type":"VirtualMachine"},"tag_ids":[]}]"#;
        let list: Vec<AttachedTags> = json::from_str(body).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].object_id.id, "vm-42");
        assert_eq!(list[0].tag_ids, vec!["urn:a", "urn:b"]);
    }

    #[test]
    fn parses_tag_and_category_ignoring_extra_fields() {
        let tag: TagModel = json::from_str(
            r#"{"id":"urn:a","name":"lab.linux","category_id":"urn:c","description":"","used_by":[]}"#,
        )
        .unwrap();
        assert_eq!(tag.name, "lab.linux");
        assert_eq!(tag.category_id, "urn:c");
        let cat: CategoryModel = json::from_str(
            r#"{"id":"urn:c","name":"Environment","description":"","cardinality":"MULTIPLE","associable_types":[],"used_by":[]}"#,
        )
        .unwrap();
        assert_eq!(cat.name, "Environment");
    }

    #[test]
    fn classifies_http_status() {
        use reqwest::StatusCode;
        assert_eq!(status_error(StatusCode::OK), None);
        assert_eq!(status_error(StatusCode::UNAUTHORIZED), Some(TagError::Unauthenticated));
        assert_eq!(status_error(StatusCode::NOT_FOUND), Some(TagError::NotFound));
        assert!(matches!(status_error(StatusCode::FORBIDDEN), Some(TagError::Other(_))));
    }

    #[test]
    fn serializes_request_with_type_field() {
        let req = AttachedTagsRequest { object_ids: vec![ObjectId { kind: "VirtualMachine".into(), id: "vm-1".into() }] };
        assert_eq!(json::to_string(&req), r#"{"object_ids":[{"type":"VirtualMachine","id":"vm-1"}]}"#);
    }
}
