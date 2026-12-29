//! The client for the package registry's HTTP API (neyuki.cc/api).

use std::collections::BTreeMap;
use std::str::FromStr;
use std::time::Duration;

use serde_json::{Value as Json, json};

use super::paths::{PackageName, registry_url};
use super::version::Version;

/// The most a package download may be: the registry caps uploads at 40 MB
/// (`publish::MAX_ARCHIVE`), with room to spare.
const MAX_DOWNLOAD: u64 = 48 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct VersionMeta {
    pub version: Version,
    pub checksum: String,
    pub entry: String,
    pub dependencies: BTreeMap<String, String>,
    pub yanked: bool,
}

#[derive(Clone, Debug)]
pub struct PackageMeta {
    pub name: PackageName,
    pub description: String,
    pub latest: Option<Version>,
    pub versions: Vec<VersionMeta>,
}

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub name: String,
    pub description: String,
    pub latest: Option<String>,
    pub downloads: u64,
}

/// A package's owners, from `neyuki pkg owner list`.
#[derive(Clone, Debug, PartialEq)]
pub struct PackageOwners {
    /// The organization the package's scope belongs to, if any: its
    /// members may publish the package too.
    pub org: Option<String>,
    pub owners: Vec<String>,
}

/// A member of an organization and their role (`owner` or `member`).
#[derive(Clone, Debug, PartialEq)]
pub struct OrgMember {
    pub name: String,
    pub role: String,
}

/// An organization's page: its members and the names of its packages.
#[derive(Clone, Debug, PartialEq)]
pub struct OrgInfo {
    pub name: String,
    pub description: String,
    pub members: Vec<OrgMember>,
    pub packages: Vec<String>,
}

/// The HTTP method of a JSON call to the registry.
#[derive(Clone, Copy, PartialEq)]
enum Method {
    Get,
    Post,
    Put,
    Delete,
}

/// How the message for a request the registry refused with 403 begins:
/// the account is known, but may not do this.
pub const FORBIDDEN: &str = "permission denied";

/// Percent-encodes one path segment or query value.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{:02X}", b),
        })
        .collect()
}

/// An organization or user name as typed, without a leading `@`.
fn bare(name: &str) -> &str {
    name.trim().trim_start_matches('@')
}

/// The `key` field of every object in a JSON list.
fn strings(list: Option<&Json>, key: &str) -> Vec<String> {
    list.and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get(key).and_then(Json::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

pub struct Registry {
    base: String,
    agent: ureq::Agent,
    token: Option<String>,
}

fn user_agent() -> String {
    format!(
        "neyuki/{} ({})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS
    )
}

/// The HTTP client for Neyuki's own downloads; a request may take `timeout`.
pub(crate) fn http_agent(timeout: Duration) -> ureq::Agent {
    // TLS through the platform library and the OS trust store, as in
    // `@neyuki/http` (see src/vm/libs/http.rs for why).
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    ureq::config::Config::builder()
        .tls_config(tls)
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .user_agent(user_agent())
        .build()
        .new_agent()
}

impl Registry {
    pub fn new(token: Option<String>) -> Self {
        Self::at(registry_url(), token)
    }

    /// A client for the registry at `base` (no trailing slash).
    pub fn at(base: String, token: Option<String>) -> Self {
        Self {
            base,
            agent: http_agent(Duration::from_secs(120)),
            token,
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    fn token(&self) -> Result<&str, String> {
        self.token
            .as_deref()
            .ok_or_else(|| "not logged in; run 'neyuki pkg login' first".to_string())
    }

    /// Reads a response: the JSON body on success, the registry's error
    /// message otherwise.
    fn finish(
        &self,
        result: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<Json, String> {
        let mut response =
            result.map_err(|e| format!("cannot reach the registry at {}: {}", self.base, e))?;
        let status = response.status().as_u16();
        let text = response
            .body_mut()
            .with_config()
            .limit(4 * 1024 * 1024)
            .read_to_string()
            .map_err(|e| format!("cannot read the registry's answer: {}", e))?;
        let body: Json = serde_json::from_str(&text).unwrap_or(Json::Null);
        if (200..300).contains(&status) {
            return Ok(body);
        }
        let message = body
            .get("error")
            .and_then(Json::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("the registry answered {}", status));
        let code = body.get("code").and_then(Json::as_str).unwrap_or_default();
        Err(match (status, code) {
            (403, "forbidden" | "wrong_scope") => format!("{}: {}", FORBIDDEN, message),
            // A registry from before organizations and co-owners.
            (404, "not_found") if message == "No such endpoint." => format!(
                "the registry at {} does not support this command yet",
                self.base
            ),
            _ => message,
        })
    }

    /// A JSON call. With `auth` the token is required; otherwise it is
    /// sent when there is one.
    fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Json>,
        auth: bool,
    ) -> Result<Json, String> {
        let url = self.url(path);
        let token = if auth {
            Some(self.token()?)
        } else {
            self.token.as_deref()
        };
        let bearer = token.map(|t| format!("Bearer {}", t));
        let result = match method {
            Method::Get | Method::Delete => {
                let mut request = if method == Method::Get {
                    self.agent.get(&url)
                } else {
                    self.agent.delete(&url)
                };
                request = request.header("accept", "application/json");
                if let Some(bearer) = &bearer {
                    request = request.header("authorization", bearer);
                }
                request.call()
            }
            Method::Post | Method::Put => {
                let mut request = if method == Method::Post {
                    self.agent.post(&url)
                } else {
                    self.agent.put(&url)
                };
                request = request
                    .header("accept", "application/json")
                    .header("content-type", "application/json");
                if let Some(bearer) = &bearer {
                    request = request.header("authorization", bearer);
                }
                request.send(body.unwrap_or_else(|| json!({})).to_string())
            }
        };
        self.finish(result)
    }

    fn get_json(&self, path: &str) -> Result<Json, String> {
        self.finish(
            self.agent
                .get(&self.url(path))
                .header("accept", "application/json")
                .call(),
        )
    }

    pub fn package(&self, name: &PackageName) -> Result<PackageMeta, String> {
        let body = self.get_json(&format!("/api/packages/{}", name))?;
        parse_package(name, &body)
    }

    /// The archive for one version, checked against `checksum`.
    pub fn download(
        &self,
        name: &PackageName,
        version: &Version,
        checksum: &str,
    ) -> Result<Vec<u8>, String> {
        let url = self.url(&format!("/api/packages/{}/download/{}.tgz", name, version));
        let mut response = self
            .agent
            .get(&url)
            .call()
            .map_err(|e| format!("cannot download {}@{}: {}", name, version, e))?;
        if !response.status().is_success() {
            let _ = self.finish(Ok(response))?;
            return Err(format!("cannot download {}@{}", name, version));
        }
        let bytes = response
            .body_mut()
            .with_config()
            .limit(MAX_DOWNLOAD)
            .read_to_vec()
            .map_err(|e| format!("cannot download {}@{}: {}", name, version, e))?;
        let actual = super::sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(checksum) {
            return Err(format!(
                "checksum mismatch for {}@{}: expected {}, got {}. The download is corrupt or \
                 was tampered with; nothing was installed",
                name, version, checksum, actual
            ));
        }
        Ok(bytes)
    }

    pub fn search(&self, query: &str) -> Result<(u64, Vec<SearchHit>), String> {
        let body = self.get_json(&format!("/api/packages?q={}", encode(query)))?;
        let total = body.get("total").and_then(Json::as_u64).unwrap_or(0);
        let hits = body
            .get("packages")
            .and_then(Json::as_array)
            .map(|list| {
                list.iter()
                    .map(|p| SearchHit {
                        name: p
                            .get("name")
                            .and_then(Json::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        description: p
                            .get("description")
                            .and_then(Json::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        latest: p.get("latest").and_then(Json::as_str).map(str::to_string),
                        downloads: p.get("downloads").and_then(Json::as_u64).unwrap_or(0),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok((total, hits))
    }

    /// The account the token belongs to: (username, email verified).
    pub fn whoami(&self) -> Result<(String, bool), String> {
        let token = self.token()?;
        let body = self.finish(
            self.agent
                .get(&self.url("/api/me"))
                .header("authorization", &format!("Bearer {}", token))
                .call(),
        )?;
        let user = body
            .get("user")
            .filter(|u| !u.is_null())
            .ok_or("the token is not valid")?;
        let name = user
            .get("username")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_string();
        let verified = user
            .get("emailVerified")
            .and_then(Json::as_bool)
            .unwrap_or(false);
        Ok((name, verified))
    }

    pub fn publish(
        &self,
        name: &PackageName,
        version: &Version,
        metadata: &Json,
        tarball: &[u8],
    ) -> Result<Json, String> {
        let token = self.token()?;
        let boundary = format!("neyuki-{}", &super::sha256_hex(tarball)[..24]);
        let mut body = Vec::with_capacity(tarball.len() + 4096);
        body.extend_from_slice(
            format!(
                "--{b}\r\nContent-Disposition: form-data; name=\"metadata\"\r\nContent-Type: application/json\r\n\r\n{m}\r\n\
                 --{b}\r\nContent-Disposition: form-data; name=\"tarball\"; filename=\"package.tgz\"\r\nContent-Type: application/gzip\r\n\r\n",
                b = boundary,
                m = metadata
            )
            .as_bytes(),
        );
        body.extend_from_slice(tarball);
        body.extend_from_slice(format!("\r\n--{}--\r\n", boundary).as_bytes());

        self.finish(
            self.agent
                .put(&self.url(&format!("/api/packages/{}/versions/{}", name, version)))
                .header("authorization", &format!("Bearer {}", token))
                .header(
                    "content-type",
                    &format!("multipart/form-data; boundary={}", boundary),
                )
                .send(&body[..]),
        )
    }

    pub fn yank(
        &self,
        name: &PackageName,
        version: &Version,
        yanked: bool,
    ) -> Result<Json, String> {
        let token = self.token()?;
        self.finish(
            self.agent
                .post(&self.url(&format!("/api/packages/{}/versions/{}/yank", name, version)))
                .header("authorization", &format!("Bearer {}", token))
                .header("content-type", "application/json")
                .send(json!({ "yanked": yanked }).to_string()),
        )
    }

    /// The users who own `name`, and the organization its scope belongs to.
    pub fn owners(&self, name: &PackageName) -> Result<PackageOwners, String> {
        let path = format!("/api/packages/{}/owners", name);
        let body = self.call(Method::Get, &path, None, false)?;
        Ok(PackageOwners {
            org: body.get("org").and_then(Json::as_str).map(str::to_string),
            owners: strings(body.get("owners"), "username"),
        })
    }

    pub fn add_owner(&self, name: &PackageName, username: &str) -> Result<Json, String> {
        let path = format!("/api/packages/{}/owners", name);
        let body = json!({ "username": bare(username) });
        self.call(Method::Post, &path, Some(body), true)
    }

    pub fn remove_owner(&self, name: &PackageName, username: &str) -> Result<Json, String> {
        let path = format!("/api/packages/{}/owners/{}", name, encode(bare(username)));
        self.call(Method::Delete, &path, None, true)
    }

    /// Creates the organization `name`; the token's user becomes its owner.
    pub fn create_org(&self, name: &str) -> Result<Json, String> {
        let body = json!({ "name": bare(name) });
        self.call(Method::Post, "/api/orgs", Some(body), true)
    }

    /// The organizations the token's user belongs to, as (name, role).
    pub fn my_orgs(&self) -> Result<Vec<(String, String)>, String> {
        let body = self.call(Method::Get, "/api/me/orgs", None, true)?;
        let orgs = body.get("orgs").and_then(Json::as_array);
        Ok(orgs
            .map(|orgs| {
                orgs.iter()
                    .filter_map(|o| {
                        let name = o.get("name")?.as_str()?;
                        let role = o.get("role")?.as_str()?;
                        Some((name.to_string(), role.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// An organization's members and packages.
    pub fn org(&self, name: &str) -> Result<OrgInfo, String> {
        let path = format!("/api/orgs/{}", encode(bare(name)));
        let body = self.call(Method::Get, &path, None, false)?;
        let field = |key: &str| {
            body.get("org")
                .and_then(|o| o.get(key))
                .and_then(Json::as_str)
                .map(str::to_string)
        };
        let members = body
            .get("members")
            .and_then(Json::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|m| {
                        Some(OrgMember {
                            name: m.get("username")?.as_str()?.to_string(),
                            role: m.get("role")?.as_str()?.to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(OrgInfo {
            name: field("name").unwrap_or_else(|| bare(name).to_string()),
            description: field("description").unwrap_or_default(),
            members,
            packages: strings(body.get("packages"), "name"),
        })
    }

    pub fn add_org_member(&self, org: &str, username: &str, role: &str) -> Result<Json, String> {
        let path = format!("/api/orgs/{}/members", encode(bare(org)));
        let body = json!({ "username": bare(username), "role": role });
        self.call(Method::Post, &path, Some(body), true)
    }

    pub fn set_org_role(&self, org: &str, username: &str, role: &str) -> Result<Json, String> {
        let path = format!(
            "/api/orgs/{}/members/{}",
            encode(bare(org)),
            encode(bare(username))
        );
        self.call(Method::Put, &path, Some(json!({ "role": role })), true)
    }

    pub fn remove_org_member(&self, org: &str, username: &str) -> Result<Json, String> {
        let path = format!(
            "/api/orgs/{}/members/{}",
            encode(bare(org)),
            encode(bare(username))
        );
        self.call(Method::Delete, &path, None, true)
    }
}

fn parse_package(name: &PackageName, body: &Json) -> Result<PackageMeta, String> {
    let bad = || format!("the registry sent an unexpected answer for {}", name);
    let mut versions = Vec::new();
    for v in body
        .get("versions")
        .and_then(Json::as_array)
        .ok_or_else(bad)?
    {
        let text = v.get("version").and_then(Json::as_str).ok_or_else(bad)?;
        let dependencies = v
            .get("dependencies")
            .and_then(Json::as_object)
            .map(|deps| {
                deps.iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        versions.push(VersionMeta {
            version: Version::from_str(text)?,
            checksum: v
                .get("checksum")
                .and_then(Json::as_str)
                .ok_or_else(bad)?
                .to_string(),
            entry: v
                .get("entry")
                .and_then(Json::as_str)
                .unwrap_or("init.nyk")
                .to_string(),
            dependencies,
            yanked: v.get("yanked").and_then(Json::as_bool).unwrap_or(false),
        });
    }
    versions.sort_by(|a, b| b.version.cmp(&a.version));
    Ok(PackageMeta {
        name: name.clone(),
        description: body
            .get("description")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_string(),
        latest: body
            .get("latest")
            .and_then(Json::as_str)
            .and_then(|v| Version::from_str(v).ok()),
        versions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pkg::test_server::TestServer;

    fn name(text: &str) -> PackageName {
        text.parse().unwrap()
    }

    #[test]
    fn owner_and_org_requests() {
        let server = TestServer::start(17431, |request| {
            let body = match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/api/packages/@acme/router/owners") => {
                    r#"{"name":"@acme/router","org":"acme","owners":[{"username":"bob","addedAt":1}],"viewer":null}"#
                }
                ("GET", "/api/orgs/acme") => {
                    r#"{"org":{"name":"acme","description":"Tools","createdAt":1},
                        "members":[{"username":"alice","role":"owner","addedAt":1},{"username":"bob","role":"member","addedAt":2}],
                        "packages":[{"name":"@acme/router"}]}"#
                }
                ("GET", "/api/me/orgs") => r#"{"orgs":[{"name":"acme","role":"owner"}]}"#,
                _ => "{}",
            };
            (200, body.to_string())
        });
        let registry = Registry::at(server.base.clone(), Some("nyk_test".into()));
        let router = name("@acme/router");

        assert_eq!(
            registry.owners(&router).unwrap(),
            PackageOwners {
                org: Some("acme".into()),
                owners: vec!["bob".into()],
            }
        );
        let org = registry.org("@acme").unwrap();
        assert_eq!(org.name, "acme");
        assert_eq!(org.description, "Tools");
        assert_eq!(
            org.members,
            vec![
                OrgMember {
                    name: "alice".into(),
                    role: "owner".into()
                },
                OrgMember {
                    name: "bob".into(),
                    role: "member".into()
                },
            ]
        );
        assert_eq!(org.packages, vec!["@acme/router".to_string()]);
        assert_eq!(
            registry.my_orgs().unwrap(),
            vec![("acme".to_string(), "owner".to_string())]
        );

        server.clear();
        registry.add_owner(&router, "@carol").unwrap();
        registry.remove_owner(&router, "carol").unwrap();
        registry.create_org("@acme").unwrap();
        registry.add_org_member("acme", "dave", "owner").unwrap();
        registry.set_org_role("@acme", "dave", "member").unwrap();
        registry.remove_org_member("acme", "@dave").unwrap();

        let sent: Vec<(String, String, Json)> = server
            .requests()
            .into_iter()
            .map(|r| {
                assert_eq!(r.authorization.as_deref(), Some("Bearer nyk_test"));
                let body = serde_json::from_str(&r.body).unwrap_or(Json::Null);
                (r.method, r.path, body)
            })
            .collect();
        let expected = vec![
            (
                "POST",
                "/api/packages/@acme/router/owners",
                json!({ "username": "carol" }),
            ),
            (
                "DELETE",
                "/api/packages/@acme/router/owners/carol",
                Json::Null,
            ),
            ("POST", "/api/orgs", json!({ "name": "acme" })),
            (
                "POST",
                "/api/orgs/acme/members",
                json!({ "username": "dave", "role": "owner" }),
            ),
            (
                "PUT",
                "/api/orgs/acme/members/dave",
                json!({ "role": "member" }),
            ),
            ("DELETE", "/api/orgs/acme/members/dave", Json::Null),
        ];
        let expected: Vec<(String, String, Json)> = expected
            .into_iter()
            .map(|(m, p, b)| (m.to_string(), p.to_string(), b))
            .collect();
        assert_eq!(sent, expected);
    }

    #[test]
    fn publish_and_yank_under_an_org() {
        let server = TestServer::start(17434, |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("PUT", "/api/packages/@acme/router/versions/1.0.0") => (
                    201,
                    r#"{"name":"@acme/router","version":"1.0.0"}"#.to_string(),
                ),
                ("PUT", "/api/packages/@other/router/versions/1.0.0") => (
                    403,
                    r#"{"error":"You are not a member of the organization @other. Ask one of its owners to add you.","code":"forbidden"}"#
                        .to_string(),
                ),
                ("POST", "/api/packages/@acme/router/versions/1.0.0/yank") => {
                    (200, r#"{"latest":null}"#.to_string())
                }
                _ => (404, r#"{"error":"No such endpoint."}"#.to_string()),
            }
        });
        let registry = Registry::at(server.base.clone(), Some("nyk_test".into()));
        let version: Version = "1.0.0".parse().unwrap();
        let metadata = json!({ "name": "@acme/router", "version": "1.0.0" });

        // An organization scope is published to like a username.
        registry
            .publish(&name("@acme/router"), &version, &metadata, b"tgz")
            .unwrap();
        registry
            .yank(&name("@acme/router"), &version, true)
            .unwrap();
        let err = registry
            .publish(&name("@other/router"), &version, &metadata, b"tgz")
            .unwrap_err();
        assert_eq!(
            err,
            "permission denied: You are not a member of the organization @other. \
             Ask one of its owners to add you."
        );
        let sent: Vec<String> = server
            .requests()
            .into_iter()
            .map(|r| format!("{} {}", r.method, r.path))
            .collect();
        assert_eq!(
            sent,
            vec![
                "PUT /api/packages/@acme/router/versions/1.0.0",
                "POST /api/packages/@acme/router/versions/1.0.0/yank",
                "PUT /api/packages/@other/router/versions/1.0.0",
            ]
        );
    }

    #[test]
    fn refusals_say_why() {
        let server = TestServer::start(17432, |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/api/packages/@alice/x/owners") => (
                    403,
                    r#"{"error":"Only owners of @alice/x can change who owns it.","code":"forbidden"}"#
                        .to_string(),
                ),
                ("DELETE", "/api/orgs/acme/members/alice") => (
                    409,
                    r#"{"error":"@acme needs at least one owner. Make someone else an owner first.","code":"last_owner"}"#
                        .to_string(),
                ),
                _ => (
                    404,
                    r#"{"error":"No such endpoint.","code":"not_found"}"#.to_string(),
                ),
            }
        });
        let registry = Registry::at(server.base.clone(), Some("nyk_test".into()));

        let err = registry.add_owner(&name("@alice/x"), "bob").unwrap_err();
        assert_eq!(
            err,
            "permission denied: Only owners of @alice/x can change who owns it."
        );
        let err = registry.remove_org_member("acme", "alice").unwrap_err();
        assert!(err.starts_with("@acme needs at least one owner"), "{err}");
        // A registry from before organizations.
        let err = registry.create_org("acme").unwrap_err();
        assert!(err.contains("does not support this command yet"), "{err}");

        server.clear();
        let anonymous = Registry::at(server.base.clone(), None);
        let err = anonymous.add_owner(&name("@alice/x"), "bob").unwrap_err();
        assert!(err.contains("not logged in"), "{err}");
        assert!(
            server.requests().is_empty(),
            "nothing is sent without a token"
        );
    }
}
