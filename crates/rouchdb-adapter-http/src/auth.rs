/// CouchDB authentication helpers.
///
/// Supports cookie-based authentication (`_session` endpoint),
/// session inspection, and user signup.
use reqwest::Client;
use serde::{Deserialize, Serialize};

use rouchdb_core::error::Result;

/// A CouchDB session response.
///
/// `#[non_exhaustive]`: fields may be added in minor releases.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Session {
    pub ok: bool,
    #[serde(rename = "userCtx")]
    pub user_ctx: UserContext,
}

/// User context from a session response.
///
/// `#[non_exhaustive]`: fields may be added in minor releases.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UserContext {
    pub name: Option<String>,
    pub roles: Vec<String>,
}

/// `POST /_session` reply: CouchDB puts `name` and `roles` at the top level
/// here (only `GET /_session` nests them in `userCtx`); accept both.
#[derive(Deserialize)]
struct LoginResponse {
    ok: bool,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    roles: Vec<String>,
    #[serde(rename = "userCtx", default)]
    user_ctx: Option<UserContext>,
}

/// A client that handles CouchDB authentication.
///
/// Uses cookie-based auth (`_session` endpoint). The internal `reqwest::Client`
/// has a cookie store enabled, so after `login()` all subsequent requests
/// automatically include the auth cookie.
pub struct AuthClient {
    client: Client,
    server_url: String,
}

impl AuthClient {
    /// Create a new auth client for the given CouchDB server URL.
    pub fn new(server_url: &str) -> Self {
        let client =
            crate::client_builder(crate::DEFAULT_CONNECT_TIMEOUT, crate::DEFAULT_READ_TIMEOUT)
                .cookie_store(true)
                .build()
                .unwrap_or_default();
        Self {
            client,
            server_url: server_url.trim_end_matches('/').to_string(),
        }
    }

    /// Get the underlying reqwest client (with cookie store).
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Get the server URL.
    pub fn server_url(&self) -> &str {
        &self.server_url
    }

    /// Log in with username and password (cookie-based auth).
    pub async fn login(&self, username: &str, password: &str) -> Result<Session> {
        let resp = self
            .client
            .post(format!("{}/_session", self.server_url))
            .json(&serde_json::json!({"name": username, "password": password}))
            .send()
            .await
            .map_err(crate::transport_error)?;
        let resp = crate::check_response(resp).await?;

        let login = resp
            .json::<LoginResponse>()
            .await
            .map_err(crate::transport_error)?;
        Ok(Session {
            ok: login.ok,
            user_ctx: login.user_ctx.unwrap_or(UserContext {
                name: login.name,
                roles: login.roles,
            }),
        })
    }

    /// Log out (delete session cookie).
    ///
    /// CouchDB logs a client out by sending a response that clears the
    /// cookie. After an error the session may still be active and the cookie
    /// may still be sent, by this client and by every adapter that shares
    /// it: try again, or drop them all. `Unauthorized` can mean that the
    /// session had already expired (on a server that requires a valid user).
    pub async fn logout(&self) -> Result<()> {
        let resp = self
            .client
            .delete(format!("{}/_session", self.server_url))
            .send()
            .await
            .map_err(crate::transport_error)?;
        crate::check_response(resp).await?;
        Ok(())
    }

    /// Get the current session.
    pub async fn get_session(&self) -> Result<Session> {
        let resp = self
            .client
            .get(format!("{}/_session", self.server_url))
            .send()
            .await
            .map_err(crate::transport_error)?;
        let resp = crate::check_response(resp).await?;

        resp.json::<Session>().await.map_err(crate::transport_error)
    }

    /// Create a new user in the `_users` database.
    pub async fn sign_up(&self, username: &str, password: &str, roles: Vec<String>) -> Result<()> {
        let user_id = format!("org.couchdb.user:{}", username);
        let user_doc = serde_json::json!({
            "_id": user_id,
            "name": username,
            "password": password,
            "roles": roles,
            "type": "user"
        });

        let resp = self
            .client
            .put(user_doc_url(&self.server_url, &user_id))
            .json(&user_doc)
            .send()
            .await
            .map_err(crate::transport_error)?;
        crate::check_response(resp).await?;

        Ok(())
    }
}

/// URL of a `_users` document. The id is percent-encoded so a name with `/`,
/// `#`, `?` or spaces cannot address another resource.
fn user_doc_url(server_url: &str, user_id: &str) -> String {
    format!("{}/_users/{}", server_url, crate::urlencoded(user_id))
}

#[cfg(test)]
mod tests {
    use super::AuthClient;
    use crate::tests::{json_response, recording_stub_server, scripted_server};
    use rouchdb_core::error::RouchError;

    #[tokio::test]
    async fn login_reads_couchdb_session_reply() {
        // Verbatim CouchDB 3 reply to POST /_session: no `userCtx`.
        let (url, _) = recording_stub_server(json_response(
            "200 OK",
            r#"{"ok":true,"name":"admin","roles":["_admin"]}"#,
        ))
        .await;
        let session = AuthClient::new(&url)
            .login("admin", "password")
            .await
            .unwrap();
        assert!(session.ok);
        assert_eq!(session.user_ctx.name.as_deref(), Some("admin"));
        assert_eq!(session.user_ctx.roles, vec!["_admin"]);
    }

    #[tokio::test]
    async fn logout_deletes_the_server_session() {
        let (url, requests) =
            recording_stub_server(json_response("200 OK", r#"{"ok":true}"#)).await;
        let auth = AuthClient::new(&format!("{url}/"));
        assert_eq!(auth.server_url(), url);

        auth.logout().await.unwrap();
        assert_eq!(*requests.lock().unwrap(), vec!["DELETE /_session HTTP/1.1"]);
    }

    const LOGIN: &str = "200 OK\r\nSet-Cookie: AuthSession=c2Vzc2lvbg; Version=1; Path=/; HttpOnly";
    const LOGOUT: &str = "200 OK\r\nSet-Cookie: AuthSession=; Version=1; Path=/; HttpOnly";

    /// Issue 52: a rejected logout is an error, and it can be tried again.
    #[tokio::test]
    async fn logout_reports_a_rejected_request() {
        let ok = || r#"{"ok":true}"#.to_string();
        let session = r#"{"ok":true,"userCtx":{"name":null,"roles":[]}}"#;
        let (url, requests) = scripted_server(vec![
            (LOGIN, r#"{"ok":true,"name":"bob","roles":[]}"#.into()),
            ("503 Service Unavailable", "upstream down".into()),
            (LOGOUT, ok()),
            ("200 OK", session.into()),
        ])
        .await;
        let auth = AuthClient::new(&url);
        auth.login("bob", "x").await.unwrap();
        let err = auth.logout().await.unwrap_err();
        assert!(err.to_string().contains("503"), "{err}");
        auth.logout().await.unwrap();
        assert_eq!(auth.get_session().await.unwrap().user_ctx.name, None);

        let requests = requests.lock().unwrap();
        let sends_session: Vec<bool> = requests
            .iter()
            .map(|r| r.header("cookie") == Some("AuthSession=c2Vzc2lvbg"))
            .collect();
        // Login, the failed logout, its retry (still with the cookie), and
        // a request after the logout.
        assert_eq!(sends_session, [false, true, true, false]);
    }

    #[tokio::test]
    async fn session_requests_map_error_statuses() {
        let unauthorized = r#"{"error":"unauthorized","reason":"Authentication required."}"#;
        let (url, _) = scripted_server(vec![
            ("401 Unauthorized", unauthorized.into()),
            ("401 Unauthorized", unauthorized.into()),
        ])
        .await;
        let auth = AuthClient::new(&url);
        assert!(matches!(
            auth.get_session().await,
            Err(RouchError::Unauthorized)
        ));
        assert!(matches!(auth.logout().await, Err(RouchError::Unauthorized)));
    }

    #[tokio::test]
    async fn sign_up_escapes_the_user_id() {
        let (url, requests) = recording_stub_server(json_response(
            "201 Created",
            r#"{"ok":true,"id":"org.couchdb.user:x","rev":"1-a"}"#,
        ))
        .await;
        let auth = AuthClient::new(&url);
        auth.sign_up("bob/evil#x?y z", "pw", vec![]).await.unwrap();

        // One request, for the whole id, not an attachment of
        // `org.couchdb.user:bob` with the rest cut off as a fragment.
        assert_eq!(
            *requests.lock().unwrap(),
            vec!["PUT /_users/org.couchdb.user%3Abob%2Fevil%23x%3Fy%20z HTTP/1.1"]
        );
    }
}
