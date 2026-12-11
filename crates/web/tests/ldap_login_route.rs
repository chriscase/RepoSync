//! Sign-in with a directory beside local accounts: a user the directory knows
//! signs in with the directory password only, local accounts keep their
//! local password, and an empty password never reaches the directory.
//!
//! The server under test talks to a real LDAP conversation: the fake
//! directory in `support/fake_directory.rs` answers binds and searches on a
//! local port and can be stopped.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use reposync_core::config::{AppConfig, IdentityConfig};
use reposync_core::db::queries::AccessUpdate;
use reposync_core::db::Database;
use reposync_core::git::GitClient;
use reposync_core::identity::IdentityMapper;
use reposync_core::import::ImportProgress;
use reposync_core::ldap_auth::LdapConfig;
use reposync_core::models::{AuthSource, User};
use reposync_core::svn::SvnClient;
use reposync_core::sync_engine::SyncEngine;
use reposync_web::api;
use reposync_web::AppState;
use serde_json::{json, Value};

#[path = "support/fake_directory.rs"]
mod fake_directory;
use fake_directory::{FakeDirectory, Person, BASE_DN, SERVICE_DN, SERVICE_PASSWORD};

const ADMIN_LOCAL: &str = "admin-local-password";
const ALICE_DIRECTORY: &str = "alice-directory-password";
const BOB_DIRECTORY: &str = "bob-directory-password";
const BOB_LOCAL: &str = "bob-local-password";

fn people() -> Vec<Person> {
    vec![
        Person {
            uid: "alice",
            password: ALICE_DIRECTORY,
            cn: "Alice Example",
            mail: "alice@lab.invalid",
        },
        Person {
            uid: "bob",
            password: BOB_DIRECTORY,
            cn: "Bob Example",
            mail: "bob@lab.invalid",
        },
    ]
}

struct Server {
    addr: SocketAddr,
    state: Arc<AppState>,
    client: reqwest::Client,
    _tmp: tempfile::TempDir,
}

impl Server {
    /// A server whose only account is the built-in local administrator.
    async fn start() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let git_repo_path = tmp.path().join("git-repo");
        git2::Repository::init(&git_repo_path).expect("git init");
        let config: AppConfig = toml::from_str(&format!(
            "[daemon]\ndata_dir = \"{}\"\n\n[svn]\nurl = \"https://svn.test.invalid/repo\"\nusername = \"testuser\"\npassword_env = \"\"\n\n[github]\nrepo = \"test/repo\"\ntoken_env = \"\"\n",
            tmp.path().display().to_string().replace('\\', "/")
        ))
        .expect("config");

        let web_db = Database::in_memory().expect("web db");
        web_db.initialize().expect("web db init");
        let engine_db = Database::in_memory().expect("engine db");
        engine_db.initialize().expect("engine db init");
        let sync_engine = Arc::new(SyncEngine::new(
            config.clone(),
            engine_db,
            SvnClient::new("https://svn.test.invalid/repo", "testuser", ""),
            GitClient::new(&git_repo_path).expect("git client"),
            Arc::new(IdentityMapper::new(&IdentityConfig::default()).expect("identity mapper")),
        ));
        let (sync_tx, _sync_rx) = tokio::sync::mpsc::channel(1);
        let (ws_tx, _) = tokio::sync::broadcast::channel(16);
        let state = Arc::new(AppState {
            db: web_db,
            sync_engine,
            config,
            sync_trigger: sync_tx,
            ws_broadcast: ws_tx,
            sessions: tokio::sync::RwLock::new(HashMap::new()),
            import_progress: Arc::new(tokio::sync::RwLock::new(ImportProgress::default())),
            config_path: tmp.path().join("config.toml"),
            prev_net_snapshot: std::sync::Mutex::new(None),
            repo_import_progress: tokio::sync::RwLock::new(HashMap::new()),
            login_attempts: std::sync::Mutex::new(HashMap::new()),
            import_handles: tokio::sync::Mutex::new(Vec::new()),
            scheduler_service: std::sync::Mutex::new(reposync_web::SchedulerServiceState::running()),
        });
        let app = Router::new()
            .merge(api::auth::routes())
            .merge(api::users::routes())
            .merge(api::audit::routes())
            .merge(api::status::routes())
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .ok();
        });
        let server = Self {
            addr,
            state,
            client: reqwest::Client::new(),
            _tmp: tmp,
        };
        server.add_user("admin", Some(ADMIN_LOCAL), AuthSource::Local, "admin");
        server
    }

    /// Store an account. `password` is its local password; `None` stores a
    /// hash of something nobody knows, as directory provisioning does.
    fn add_user(&self, name: &str, password: Option<&str>, source: AuthSource, role: &str) {
        let unknown = uuid_like(name);
        let hash = bcrypt::hash(password.unwrap_or(&unknown), 4).expect("hash");
        let now = "2026-01-01T00:00:00+00:00".to_string();
        self.state
            .db
            .insert_user(&User {
                id: format!("id-{name}"),
                username: name.into(),
                display_name: name.into(),
                email: format!("{name}@local.invalid"),
                password_hash: hash,
                auth_source: source,
                role: role.into(),
                enabled: true,
                created_at: now.clone(),
                updated_at: now,
            })
            .expect("insert user");
    }

    fn directory_config(directory: &FakeDirectory, service_bind: bool) -> LdapConfig {
        LdapConfig {
            url: directory.url(),
            base_dn: BASE_DN.into(),
            search_filter: "(uid={0})".into(),
            display_name_attr: "cn".into(),
            email_attr: "mail".into(),
            group_attr: "memberOf".into(),
            bind_dn: service_bind.then(|| SERVICE_DN.to_string()),
            bind_password: service_bind.then(|| SERVICE_PASSWORD.to_string()),
            tls_verify: true,
        }
    }

    /// Switch directory sign-in on, with or without a service account.
    fn enable_directory(&self, directory: &FakeDirectory, service_bind: bool) {
        self.state
            .db
            .save_ldap_config(&Self::directory_config(directory, service_bind), true)
            .expect("save ldap config");
    }

    async fn login(&self, username: &str, password: &str) -> (u16, Value) {
        // Ten attempts a minute per address is the product's limit; these
        // tests are not about it.
        self.state.login_attempts.lock().unwrap().clear();
        let response = self
            .client
            .post(format!("http://{}/api/auth/login", self.addr))
            .json(&json!({"username": username, "password": password}))
            .send()
            .await
            .expect("login request");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn token(&self, username: &str, password: &str) -> String {
        let (status, body) = self.login(username, password).await;
        assert_eq!(status, 200, "{username} signs in: {body}");
        body["token"].as_str().expect("token").to_string()
    }

    async fn api(
        &self,
        method: &str,
        path: &str,
        token: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut request = self
            .client
            .request(
                method.parse().expect("method"),
                format!("http://{}{}", self.addr, path),
            )
            .bearer_auth(token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("api request");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    fn user(&self, name: &str) -> Option<User> {
        self.state.db.get_user_by_username(name).expect("user")
    }

    fn source(&self, name: &str) -> Option<AuthSource> {
        self.user(name).map(|user| user.auth_source)
    }

    /// Sign-in log entries of one action, oldest first, as `(author, details)`.
    fn audit(&self, action: &str) -> Vec<(String, Value)> {
        let (mut rows, _) = self
            .state
            .db
            .list_sign_in_audit(None, Some(action), 100, 0)
            .expect("audit");
        rows.reverse();
        rows.into_iter()
            .map(|row| {
                assert!(row.success, "{action} is informational, not a failure");
                (
                    row.author.unwrap_or_default(),
                    serde_json::from_str(row.details.as_deref().unwrap_or("null")).expect("json"),
                )
            })
            .collect()
    }

    /// Nothing the audit and sign-in logs hold contains any of the
    /// passwords used here.
    fn assert_no_password_in_audit(&self) {
        let mut rows = self.state.db.list_audit_log(1000, 0).expect("audit");
        rows.extend(
            self.state
                .db
                .list_sign_in_audit(None, None, 1000, 0)
                .expect("sign-in log")
                .0,
        );
        for row in rows {
            let text = format!(
                "{} {} {}",
                row.action,
                row.author.unwrap_or_default(),
                row.details.unwrap_or_default()
            );
            for secret in [
                ADMIN_LOCAL,
                ALICE_DIRECTORY,
                BOB_DIRECTORY,
                BOB_LOCAL,
                SERVICE_PASSWORD,
                "wrong-password",
            ] {
                assert!(
                    !text.contains(secret),
                    "audit entry holds a password: {text}"
                );
            }
        }
    }
}

fn uuid_like(seed: &str) -> String {
    format!("nobody-knows-{seed}-{:?}", Instant::now())
}

/// The answer to a wrong password for an account that has nothing to do
/// with the directory. Every refusal must look the same.
async fn ordinary_refusal(server: &Server) -> (u16, Value) {
    let refusal = server.login("admin", "wrong-password").await;
    assert_eq!(refusal.0, 401);
    refusal
}

// ---------------------------------------------------------------------------
// A directory searched with a service account: it can tell an unknown name
// from a wrong password.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_directory_user_signs_in_with_the_directory_password_and_becomes_a_directory_account() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);

    let (status, body) = server.login("alice", ALICE_DIRECTORY).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["user"]["username"], "alice");
    assert_eq!(body["user"]["email"], "alice@lab.invalid");
    assert_eq!(server.source("alice"), Some(AuthSource::Ldap));
    // A new directory account is not a change of an existing one.
    assert!(server.audit("login_source_changed").is_empty());
    assert!(server.audit("login_local_fallback").is_empty());
    assert!(server.audit("login_refused_directory").is_empty());

    // A wrong password for her: the directory has her, so it is a refusal.
    let refusal = server.login("alice", "wrong-password").await;
    assert_eq!(refusal, ordinary_refusal(&server).await);
    let refused = server.audit("login_refused_directory");
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].0, "alice");
    assert_eq!(
        refused[0].1,
        json!({"reason": "directory_rejected", "directory": "rejected", "account_source": "ldap"})
    );
    server.assert_no_password_in_audit();
}

#[tokio::test]
async fn a_local_password_under_a_directory_users_name_is_not_tried() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);
    // A local account with the name of a directory user and another password.
    server.add_user("bob", Some(BOB_LOCAL), AuthSource::Local, "user");

    // The local password is correct for the stored hash, and refused.
    let refusal = server.login("bob", BOB_LOCAL).await;
    assert_eq!(refusal, ordinary_refusal(&server).await);
    // The directory said it has bob: his account is a directory one now.
    assert_eq!(server.source("bob"), Some(AuthSource::Ldap));
    let changed = server.audit("login_source_changed");
    assert_eq!(
        changed,
        vec![(
            "bob".to_string(),
            json!({"from": "local", "to": "ldap", "cause": "directory_rejected"})
        )]
    );
    let refused = server.audit("login_refused_directory");
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].0, "bob");
    assert_eq!(
        refused[0].1,
        json!({"reason": "directory_rejected", "directory": "rejected", "account_source": "local"})
    );
    assert!(
        server
            .audit("login_local_fallback")
            .iter()
            .all(|(author, _)| author != "bob"),
        "bob never signed in locally"
    );

    // Another case of the name is the same person.
    assert_eq!(server.login("BOB", BOB_LOCAL).await.0, 401);

    // The directory password signs him in, into the same account, and that
    // is not another change.
    let (status, body) = server.login("bob", BOB_DIRECTORY).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["user"]["id"], "id-bob");
    assert_eq!(server.source("bob"), Some(AuthSource::Ldap));
    assert_eq!(server.audit("login_source_changed").len(), 1);
    assert_eq!(server.login("bob", BOB_DIRECTORY).await.0, 200);
    assert_eq!(server.audit("login_source_changed").len(), 1);

    // Still no local sign-in afterwards.
    assert_eq!(server.login("bob", BOB_LOCAL).await.0, 401);
    server.assert_no_password_in_audit();
}

#[tokio::test]
async fn a_local_account_whose_name_differs_only_by_case_is_the_directory_user() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);
    server.add_user("Bob", Some(BOB_LOCAL), AuthSource::Local, "user");

    assert_eq!(server.login("Bob", BOB_LOCAL).await.0, 401);
    assert_eq!(server.login("bob", BOB_LOCAL).await.0, 401);
    assert_eq!(server.login("bob", BOB_DIRECTORY).await.0, 200);
    assert_eq!(server.source("Bob"), Some(AuthSource::Ldap));
    assert!(server.user("bob").is_none(), "one account, not two");
}

#[tokio::test]
async fn the_local_administrator_signs_in_locally_while_the_directory_is_enabled() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);

    let (status, body) = server.login("admin", ADMIN_LOCAL).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["user"]["role"], "admin");
    assert_eq!(server.source("admin"), Some(AuthSource::Local));
    let fallback = server.audit("login_local_fallback");
    assert_eq!(fallback.len(), 1);
    assert_eq!(fallback[0].0, "admin");
    assert_eq!(fallback[0].1, json!({"directory": "not_found"}));

    // The directory was asked about the name, and never given the password:
    // the service account searched, found nobody, and no user bind followed.
    assert!(directory.seen.searches.load(Ordering::SeqCst) >= 1);
    assert_eq!(
        *directory.seen.passwords.lock().unwrap(),
        vec![SERVICE_PASSWORD.to_string()]
    );

    // A wrong local password is an ordinary refusal and no fallback entry.
    assert_eq!(server.login("admin", "wrong-password").await.0, 401);
    assert_eq!(server.audit("login_local_fallback").len(), 1);
    assert!(server.audit("login_refused_directory").is_empty());
    server.assert_no_password_in_audit();
}

#[tokio::test]
async fn while_the_directory_is_down_local_accounts_sign_in_and_directory_accounts_are_refused() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);
    assert_eq!(server.login("alice", ALICE_DIRECTORY).await.0, 200);
    // A directory account that also has a known local hash, as a local
    // account has after its first directory sign-in.
    server.add_user("bob", Some(BOB_LOCAL), AuthSource::Ldap, "user");
    // A local account the directory has never heard of.
    server.add_user(
        "carol",
        Some("carol-local-password"),
        AuthSource::Local,
        "user",
    );

    directory.stop().await;

    // Local accounts: the administrator and carol.
    assert_eq!(server.login("admin", ADMIN_LOCAL).await.0, 200);
    assert_eq!(server.login("carol", "carol-local-password").await.0, 200);
    let fallback = server.audit("login_local_fallback");
    assert_eq!(
        fallback,
        vec![
            ("admin".to_string(), json!({"directory": "unavailable"})),
            ("carol".to_string(), json!({"directory": "unavailable"})),
        ]
    );

    // Directory accounts: neither the directory password nor a stored local
    // hash signs them in, and the answer is the ordinary one.
    let ordinary = ordinary_refusal(&server).await;
    assert_eq!(server.login("alice", ALICE_DIRECTORY).await, ordinary);
    assert_eq!(server.login("bob", BOB_LOCAL).await, ordinary);
    assert_eq!(server.login("bob", BOB_DIRECTORY).await, ordinary);
    let refused = server.audit("login_refused_directory");
    assert_eq!(refused.len(), 3);
    for (author, details) in &refused {
        assert!(author == "alice" || author == "bob");
        assert_eq!(
            *details,
            json!({"reason": "directory_unavailable", "directory": "unavailable", "account_source": "ldap"})
        );
    }

    // A name nobody has is refused the same way and not recorded.
    assert_eq!(server.login("nobody", "wrong-password").await, ordinary);
    assert_eq!(server.audit("login_refused_directory").len(), 3);
    server.assert_no_password_in_audit();
}

#[tokio::test]
async fn a_wrong_directory_password_creates_no_account_and_an_unknown_name_is_not_recorded() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);
    let ordinary = ordinary_refusal(&server).await;

    // alice has never signed in here; the directory has her. No account
    // has her name, so nothing is written: the log does not become a list
    // of the names the directory has.
    assert_eq!(server.login("alice", "wrong-password").await, ordinary);
    assert!(server.user("alice").is_none());
    assert!(server.audit("login_refused_directory").is_empty());
    assert!(server.audit("login_source_changed").is_empty());

    // Neither the directory nor the server has this name. What was typed
    // as a name may be anything, so it is not written down either.
    assert_eq!(
        server
            .login("typed-in-the-wrong-box", "wrong-password")
            .await,
        ordinary
    );
    assert!(server.audit("login_refused_directory").is_empty());
    assert!(server.user("typed-in-the-wrong-box").is_none());
}

#[tokio::test]
async fn a_directory_account_the_directory_no_longer_has_is_refused() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);
    server.add_user("bob", Some(BOB_LOCAL), AuthSource::Ldap, "user");
    directory.remove("bob");

    assert_eq!(
        server.login("bob", BOB_LOCAL).await,
        ordinary_refusal(&server).await
    );
    assert_eq!(server.login("bob", BOB_DIRECTORY).await.0, 401);
    let refused = server.audit("login_refused_directory");
    assert_eq!(refused.len(), 2);
    assert_eq!(
        refused[0].1,
        json!({"reason": "directory_account_not_found", "directory": "not_found", "account_source": "ldap"})
    );
}

#[tokio::test]
async fn an_empty_password_is_refused_before_the_directory_is_asked() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.add_user("bob", Some(BOB_LOCAL), AuthSource::Local, "user");
    let ordinary = {
        // Before the directory is enabled, so it stays untouched.
        let refusal = server.login("admin", "wrong-password").await;
        assert_eq!(refusal.0, 401);
        refusal
    };

    for service_bind in [true, false] {
        server.enable_directory(&directory, service_bind);
        for name in ["alice", "bob", "admin", "nobody", "ALICE"] {
            assert_eq!(
                server.login(name, "").await,
                ordinary,
                "empty password for {name}, service bind {service_bind}"
            );
        }
    }
    // The fake directory accepts an empty-password bind, as many servers
    // do. Nothing was sent to it at all.
    assert_eq!(directory.connections(), 0);
    assert_eq!(directory.seen.binds.load(Ordering::SeqCst), 0);
    assert_eq!(
        directory.seen.empty_password_binds.load(Ordering::SeqCst),
        0
    );
    assert!(server.user("alice").is_none());
    assert!(server.audit("login_refused_directory").is_empty());

    // The request without a password field at all is not a sign-in either.
    let response = server
        .client
        .post(format!("http://{}/api/auth/login", server.addr))
        .json(&json!({"username": "alice"}))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_client_error());
    assert_eq!(directory.connections(), 0);

    // With the directory switched off an empty password is refused as well.
    let mut config = Server::directory_config(&directory, true);
    config.url = directory.url();
    server.state.db.save_ldap_config(&config, false).unwrap();
    assert_eq!(server.login("admin", "").await, ordinary);
    assert_eq!(directory.connections(), 0);
}

#[tokio::test]
async fn with_the_directory_switched_off_a_directory_account_does_not_fall_back_to_its_stored_hash()
{
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    // Enabled once, then switched off again.
    server.enable_directory(&directory, true);
    assert_eq!(server.login("alice", ALICE_DIRECTORY).await.0, 200);
    server.add_user("bob", Some(BOB_LOCAL), AuthSource::Ldap, "user");
    server
        .state
        .db
        .save_ldap_config(&Server::directory_config(&directory, true), false)
        .unwrap();
    let connections = directory.connections();

    let ordinary = ordinary_refusal(&server).await;
    assert_eq!(server.login("bob", BOB_LOCAL).await, ordinary);
    assert_eq!(server.login("alice", ALICE_DIRECTORY).await, ordinary);
    let refused = server.audit("login_refused_directory");
    assert_eq!(refused.len(), 2);
    assert_eq!(
        refused[0].1,
        json!({"reason": "directory_sign_in_disabled", "directory": "not_attempted", "account_source": "ldap"})
    );

    // Local accounts sign in, and that is not a fallback: there is no
    // directory to fall back from.
    assert_eq!(server.login("admin", ADMIN_LOCAL).await.0, 200);
    assert!(server.audit("login_local_fallback").is_empty());
    assert_eq!(
        directory.connections(),
        connections,
        "the directory is not asked"
    );
}

#[tokio::test]
async fn directory_sign_in_enabled_without_a_server_refuses_directory_accounts_only() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);
    server.add_user("bob", Some(BOB_LOCAL), AuthSource::Ldap, "user");
    // Enabled, and the server address is gone.
    server.state.db.set_state("ldap_url", "").unwrap();

    assert_eq!(server.login("admin", ADMIN_LOCAL).await.0, 200);
    assert_eq!(
        server.audit("login_local_fallback"),
        vec![("admin".to_string(), json!({"directory": "unavailable"}))]
    );
    assert_eq!(server.login("bob", BOB_LOCAL).await.0, 401);
    assert_eq!(
        server.audit("login_refused_directory")[0].1["reason"],
        "directory_unavailable"
    );
    assert_eq!(directory.connections(), 0);
}

#[tokio::test]
async fn a_refusal_without_a_local_comparison_takes_about_as_long_as_a_wrong_password() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);
    // An account whose hash has the cost the product writes.
    let hash = reposync_core::crypto::hash_password("carol-local-password").unwrap();
    server.add_user("carol", None, AuthSource::Local, "user");
    server
        .state
        .db
        .update_user_password("id-carol", &hash)
        .unwrap();

    // Once before measuring: the reference hash is made on first use.
    assert_eq!(server.login("alice", "wrong-password").await.0, 401);

    let timed = |name: &'static str| {
        let server = &server;
        async move {
            let started = Instant::now();
            assert_eq!(server.login(name, "wrong-password").await.0, 401);
            started.elapsed()
        }
    };
    // carol: a local comparison that fails. alice: refused by the directory.
    // nobody: no account anywhere.
    let compared = timed("carol").await;
    let refused = timed("alice").await;
    let unknown = timed("nobody").await;
    let floor = compared / 4;
    assert!(
        refused >= floor && unknown >= floor,
        "compared {compared:?}, directory refusal {refused:?}, unknown name {unknown:?}"
    );
    assert!(compared > Duration::from_millis(1));
}

// ---------------------------------------------------------------------------
// A directory without a service account: the name and password go in one
// bind, and a refusal does not say whether the directory has the name.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn without_a_service_account_a_refused_bind_leaves_local_accounts_their_password() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, false);

    // A directory user signs in and becomes a directory account.
    assert_eq!(server.login("alice", ALICE_DIRECTORY).await.0, 200);
    assert_eq!(server.source("alice"), Some(AuthSource::Ldap));
    assert_eq!(directory.seen.searches.load(Ordering::SeqCst), 1);

    // The administrator is a local account: the directory refused the bind,
    // which says nothing about the name, and the local password is compared.
    assert_eq!(server.login("admin", ADMIN_LOCAL).await.0, 200);
    assert_eq!(
        server.audit("login_local_fallback"),
        vec![(
            "admin".to_string(),
            json!({"directory": "rejected_name_or_password"})
        )]
    );

    // A directory account is refused on the same answer.
    let ordinary = ordinary_refusal(&server).await;
    assert_eq!(server.login("alice", "wrong-password").await, ordinary);
    assert_eq!(
        server.audit("login_refused_directory"),
        vec![(
            "alice".to_string(),
            json!({"reason": "directory_account_rejected", "directory": "rejected_name_or_password", "account_source": "ldap"})
        )]
    );

    // No account and a refused bind: refused, nothing recorded.
    assert_eq!(server.login("bob", "wrong-password").await, ordinary);
    assert_eq!(server.audit("login_refused_directory").len(), 1);
}

#[tokio::test]
async fn without_a_service_account_a_same_named_local_account_is_closed_by_its_first_directory_sign_in(
) {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, false);
    server.add_user("bob", Some(BOB_LOCAL), AuthSource::Local, "user");

    // The known limit of this configuration: the directory cannot say that
    // it has bob, so his local account is a local account until the
    // directory has signed him in once.
    assert_eq!(server.login("bob", BOB_LOCAL).await.0, 200);
    assert_eq!(server.source("bob"), Some(AuthSource::Local));

    assert_eq!(server.login("bob", BOB_DIRECTORY).await.0, 200);
    assert_eq!(server.source("bob"), Some(AuthSource::Ldap));
    assert_eq!(server.login("bob", BOB_LOCAL).await.0, 401);

    // And with the directory down, he stays refused.
    directory.stop().await;
    assert_eq!(server.login("bob", BOB_LOCAL).await.0, 401);
    assert_eq!(server.login("admin", ADMIN_LOCAL).await.0, 200);
}

// ---------------------------------------------------------------------------
// Users administration
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_users_api_shows_the_source_and_refuses_a_local_password_for_a_directory_account() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);
    let alice_token = server.token("alice", ALICE_DIRECTORY).await;
    let admin = server.token("admin", ADMIN_LOCAL).await;

    let (status, users) = server.api("GET", "/api/users", &admin, None).await;
    assert_eq!(status, 200);
    let sources: Vec<(String, String)> = users
        .as_array()
        .unwrap()
        .iter()
        .map(|user| {
            (
                user["username"].as_str().unwrap().to_string(),
                user["auth_source"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        sources,
        vec![
            ("admin".to_string(), "local".to_string()),
            ("alice".to_string(), "ldap".to_string()),
        ]
    );
    let alice = server.user("alice").unwrap();
    let alice_path = format!("/api/users/{}", alice.id);
    let (_, one) = server.api("GET", &alice_path, &admin, None).await;
    assert_eq!(one["auth_source"], "ldap");
    assert!(one.get("password_hash").is_none());

    // No local password for a directory account: not from an administrator,
    // not from the user.
    for token in [&admin, &alice_token] {
        let (status, body) = server
            .api(
                "PUT",
                &alice_path,
                token,
                Some(json!({"password": "a-new-local-password"})),
            )
            .await;
        assert_eq!(status, 400, "{body}");
        assert!(
            body.to_string().contains("directory password"),
            "the refusal says why: {body}"
        );
    }
    assert_eq!(
        server.user("alice").unwrap().password_hash,
        alice.password_hash,
        "the stored hash is untouched"
    );
    // Other fields of a directory account can still be changed.
    let (status, body) = server
        .api("PUT", &alice_path, &admin, Some(json!({"role": "admin"})))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["role"], "admin");
    assert_eq!(body["auth_source"], "ldap");

    // Asking for the source the account has changes nothing; an unknown
    // source is refused.
    let (status, body) = server
        .api(
            "PUT",
            &alice_path,
            &admin,
            Some(json!({"auth_source": "ldap"})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(server.audit("login_source_changed").is_empty());
    let (status, _) = server
        .api(
            "PUT",
            &alice_path,
            &admin,
            Some(json!({"auth_source": "kerberos"})),
        )
        .await;
    assert_eq!(status, 400);
    let (status, _) = server
        .api(
            "PUT",
            &alice_path,
            &admin,
            Some(json!({"auth_source": "local"})),
        )
        .await;
    assert_eq!(status, 400, "making an account local needs a new password");
    assert_eq!(server.source("alice"), Some(AuthSource::Ldap));

    // A local user under the name of a directory account, in any case, is
    // a duplicate. So is a second local user of one name.
    for name in ["alice", "Alice", "ADMIN"] {
        let (status, body) = server
            .api(
                "POST",
                "/api/users",
                &admin,
                Some(json!({
                    "username": name, "display_name": name, "email": "x@local.invalid",
                    "password": "long-enough-password",
                })),
            )
            .await;
        assert_eq!(status, 409, "{name}: {body}");
    }
    assert_eq!(server.state.db.count_users().unwrap(), 2);

    // A new local user is a local account.
    let (status, body) = server
        .api(
            "POST",
            "/api/users",
            &admin,
            Some(json!({
                "username": "carol", "display_name": "Carol", "email": "carol@local.invalid",
                "password": "carol-local-password",
            })),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["auth_source"], "local");
    assert_eq!(server.login("carol", "carol-local-password").await.0, 200);
}

#[tokio::test]
async fn an_administrator_makes_a_directory_account_local_with_a_new_password() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);
    let bob_token = server.token("bob", BOB_DIRECTORY).await;
    let admin = server.token("admin", ADMIN_LOCAL).await;
    let bob_path = format!("/api/users/{}", server.user("bob").unwrap().id);
    let change = json!({"auth_source": "local", "password": "bob-new-local-password"});

    // Not something a user does for himself.
    let (status, _) = server
        .api("PUT", &bob_path, &bob_token, Some(change.clone()))
        .await;
    assert_eq!(status, 401);
    assert_eq!(server.source("bob"), Some(AuthSource::Ldap));

    // bob left: the directory no longer has him.
    directory.remove("bob");
    assert_eq!(server.login("bob", BOB_DIRECTORY).await.0, 401);

    let (status, body) = server.api("PUT", &bob_path, &admin, Some(change)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["auth_source"], "local");
    assert_eq!(
        server.audit("login_source_changed"),
        vec![(
            "bob".to_string(),
            json!({"from": "ldap", "to": "local", "cause": "administrator"})
        )]
    );
    assert_eq!(server.login("bob", "bob-new-local-password").await.0, 200);
    // A local account takes a password change again.
    let (status, _) = server
        .api(
            "PUT",
            &bob_path,
            &admin,
            Some(json!({"password": "bob-newer-local-password"})),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(server.login("bob", "bob-newer-local-password").await.0, 200);
    server.assert_no_password_in_audit();
    let (audit, _) = server
        .state
        .db
        .list_sign_in_audit(None, None, 1000, 0)
        .unwrap();
    assert!(audit.iter().all(|row| !row
        .details
        .as_deref()
        .unwrap_or_default()
        .contains("local-password")));
}

#[tokio::test]
async fn directory_sign_in_is_not_switched_off_while_no_local_administrator_exists() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);
    let admin = server.token("admin", ADMIN_LOCAL).await;
    let alice_token = server.token("alice", ALICE_DIRECTORY).await;
    let alice_id = server.user("alice").unwrap().id;
    let admin_id = server.user("admin").unwrap().id;
    // alice becomes an administrator and the local administrator is
    // disabled. The users API refuses the latter (see
    // `the_last_local_administrator_is_kept`), so it is done in the database,
    // as an earlier version could have left it.
    let (status, _) = server
        .api(
            "PUT",
            &format!("/api/users/{alice_id}"),
            &admin,
            Some(json!({"role": "admin"})),
        )
        .await;
    assert_eq!(status, 200);
    server
        .state
        .db
        .conn()
        .execute("UPDATE users SET enabled = 0 WHERE id = ?1", [&admin_id])
        .unwrap();

    let off = json!({
        "enabled": false, "url": directory.url(), "base_dn": BASE_DN,
        "search_filter": "(uid={0})", "display_name_attr": "cn", "email_attr": "mail",
        "group_attr": "memberOf", "bind_dn": SERVICE_DN, "bind_password": SERVICE_PASSWORD,
    });
    let (status, body) = server
        .api("PUT", "/api/admin/ldap", &alice_token, Some(off.clone()))
        .await;
    assert_eq!(status, 409, "{body}");
    assert!(body.to_string().contains("local"), "{body}");
    assert!(server.state.db.is_ldap_enabled().unwrap());
    assert_eq!(server.login("alice", ALICE_DIRECTORY).await.0, 200);

    // With a local administrator back, it can be switched off.
    let (status, _) = server
        .api(
            "PUT",
            &format!("/api/users/{admin_id}"),
            &alice_token,
            Some(json!({"enabled": true})),
        )
        .await;
    assert_eq!(status, 200);
    let (status, body) = server
        .api("PUT", "/api/admin/ldap", &alice_token, Some(off))
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(!server.state.db.is_ldap_enabled().unwrap());
    assert_eq!(server.login("admin", ADMIN_LOCAL).await.0, 200);
    assert_eq!(server.login("alice", ALICE_DIRECTORY).await.0, 401);
}

// ---------------------------------------------------------------------------
// Accounts an earlier version left local, case variants, the last local
// administrator, and who reads the sign-in entries of the audit log.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_local_account_the_directory_has_is_closed_by_its_first_refusal_also_for_outages() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);
    // As an upgrade from an earlier version leaves a directory user: local,
    // with a local password he once set.
    server.add_user("bob", Some(BOB_LOCAL), AuthSource::Local, "user");

    // Before any contact, an outage would let the local password in. Here
    // the directory answers first: it has bob, and the password is wrong.
    assert_eq!(server.login("bob", "wrong-password").await.0, 401);
    assert_eq!(server.source("bob"), Some(AuthSource::Ldap));

    directory.stop().await;
    let ordinary = ordinary_refusal(&server).await;
    assert_eq!(server.login("bob", BOB_LOCAL).await, ordinary);
    assert_eq!(server.source("bob"), Some(AuthSource::Ldap));
    // Local accounts the directory does not have still sign in.
    assert_eq!(server.login("admin", ADMIN_LOCAL).await.0, 200);
    server.assert_no_password_in_audit();
}

#[tokio::test]
async fn every_case_variant_of_a_name_the_directory_has_is_closed() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    // Without a service account: only a directory sign-in says the
    // directory has the name.
    server.enable_directory(&directory, false);
    server.add_user("Bob", Some(BOB_LOCAL), AuthSource::Local, "user");
    server.add_user("bob", Some("lower-bob-local"), AuthSource::Local, "user");
    server.add_user("BOB", Some("upper-bob-local"), AuthSource::Local, "user");

    assert_eq!(server.login("bob", BOB_DIRECTORY).await.0, 200);
    for name in ["Bob", "bob", "BOB"] {
        assert_eq!(server.source(name), Some(AuthSource::Ldap), "{name}");
    }
    let changed: Vec<String> = server
        .audit("login_source_changed")
        .into_iter()
        .map(|(author, details)| {
            assert_eq!(details["cause"], "directory_sign_in");
            author
        })
        .collect();
    assert_eq!(changed.len(), 3, "{changed:?}");

    // The refused bind says nothing about the name, and none of the local
    // passwords is tried any more.
    assert_eq!(server.login("Bob", BOB_LOCAL).await.0, 401);
    assert_eq!(server.login("bob", "lower-bob-local").await.0, 401);
    assert_eq!(server.login("BOB", "upper-bob-local").await.0, 401);
    directory.stop().await;
    assert_eq!(server.login("Bob", BOB_LOCAL).await.0, 401);
    assert_eq!(server.login("admin", ADMIN_LOCAL).await.0, 200);
}

#[tokio::test]
async fn the_last_local_administrator_is_kept() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);
    let admin = server.token("admin", ADMIN_LOCAL).await;
    let admin_path = format!("/api/users/{}", server.user("admin").unwrap().id);

    // Demote, disable (both routes) or make it a directory account: each
    // would leave nobody to sign in while the directory is down.
    for (method, body) in [
        ("PUT", Some(json!({"role": "user"}))),
        ("PUT", Some(json!({"enabled": false}))),
        ("DELETE", None),
        ("PUT", Some(json!({"auth_source": "ldap"}))),
    ] {
        let (status, answer) = server.api(method, &admin_path, &admin, body.clone()).await;
        assert_eq!(status, 409, "{method} {body:?}: {answer}");
        assert!(
            answer.to_string().contains("last enabled administrator"),
            "{answer}"
        );
    }
    let stored = server.user("admin").unwrap();
    assert_eq!(
        (stored.role.as_str(), stored.enabled, stored.auth_source),
        ("admin", true, AuthSource::Local)
    );
    // Other changes of that account are fine.
    let (status, _) = server
        .api(
            "PUT",
            &admin_path,
            &admin,
            Some(json!({"display_name": "The Administrator"})),
        )
        .await;
    assert_eq!(status, 200);

    // Even when the directory has the name, a sign-in does not take it.
    let mut people = people();
    people.push(Person {
        uid: "admin",
        password: "admin-directory-password",
        cn: "Directory Admin",
        mail: "admin@lab.invalid",
    });
    let directory_with_admin = FakeDirectory::start(people).await;
    server.enable_directory(&directory_with_admin, true);
    assert_eq!(server.login("admin", "wrong-password").await.0, 401);
    assert_eq!(server.source("admin"), Some(AuthSource::Local));
    assert_eq!(
        server.audit("login_source_kept"),
        vec![(
            "admin".to_string(),
            json!({"source": "local", "reason": "last_local_administrator"})
        )]
    );
    directory_with_admin.stop().await;
    assert_eq!(server.login("admin", ADMIN_LOCAL).await.0, 200);
    server.enable_directory(&directory, true);

    // With a second local administrator, the first may go.
    server.add_user(
        "root",
        Some("root-local-password"),
        AuthSource::Local,
        "admin",
    );
    let (status, body) = server
        .api("PUT", &admin_path, &admin, Some(json!({"role": "user"})))
        .await;
    assert_eq!(status, 200, "{body}");
    // And now root is the last one.
    let root_path = format!("/api/users/{}", server.user("root").unwrap().id);
    let (status, _) = server.api("DELETE", &root_path, &admin, None).await;
    assert_eq!(status, 401, "admin is no administrator any more");
    let root = server.token("root", "root-local-password").await;
    let (status, _) = server.api("DELETE", &root_path, &root, None).await;
    assert_eq!(status, 409);

    // While directory sign-in is off the rule holds as well: directory
    // accounts cannot sign in then, so root is the only way in.
    server
        .state
        .db
        .save_ldap_config(&Server::directory_config(&directory, true), false)
        .unwrap();
    for body in [
        json!({"auth_source": "ldap"}),
        json!({"role": "user"}),
        json!({"enabled": false}),
    ] {
        let (status, answer) = server
            .api("PUT", &root_path, &root, Some(body.clone()))
            .await;
        assert_eq!(status, 409, "{body}: {answer}");
    }
    let (status, _) = server.api("DELETE", &root_path, &root, None).await;
    assert_eq!(status, 409);
}

/// The administrators besides the last local one are directory accounts,
/// which cannot sign in while directory sign-in is off. Neither order of
/// "switch the directory off" and "demote the last local administrator"
/// leaves nobody to administer.
#[tokio::test]
async fn directory_administrators_do_not_stand_in_for_the_last_local_administrator() {
    for directory_off_first in [true, false] {
        let server = Server::start().await;
        let directory = FakeDirectory::start(people()).await;
        server.enable_directory(&directory, true);
        let admin = server.token("admin", ADMIN_LOCAL).await;
        let alice = server.token("alice", ALICE_DIRECTORY).await;
        let alice_path = format!("/api/users/{}", server.user("alice").unwrap().id);
        let admin_path = format!("/api/users/{}", server.user("admin").unwrap().id);
        let (status, _) = server
            .api("PUT", &alice_path, &admin, Some(json!({"role": "admin"})))
            .await;
        assert_eq!(status, 200);
        let off = json!({
            "enabled": false, "url": directory.url(), "base_dn": BASE_DN,
            "search_filter": "(uid={0})", "display_name_attr": "cn", "email_attr": "mail",
            "group_attr": "memberOf", "bind_dn": SERVICE_DN, "bind_password": SERVICE_PASSWORD,
        });

        if directory_off_first {
            let (status, body) = server
                .api("PUT", "/api/admin/ldap", &admin, Some(off.clone()))
                .await;
            assert_eq!(status, 200, "{body}");
        }
        for (method, body) in [
            ("PUT", Some(json!({"role": "user"}))),
            ("PUT", Some(json!({"enabled": false}))),
            ("DELETE", None),
        ] {
            for token in [&admin, &alice] {
                let (status, answer) = server.api(method, &admin_path, token, body.clone()).await;
                assert_eq!(
                    status, 409,
                    "off first {directory_off_first}: {method} {body:?}: {answer}"
                );
            }
        }
        if !directory_off_first {
            let (status, body) = server
                .api("PUT", "/api/admin/ldap", &alice, Some(off))
                .await;
            assert_eq!(status, 200, "{body}");
        }
        assert!(!server.state.db.is_ldap_enabled().unwrap());
        let stored = server.user("admin").unwrap();
        assert_eq!(
            (stored.role.as_str(), stored.enabled, stored.auth_source),
            ("admin", true, AuthSource::Local)
        );
        assert_eq!(server.login("admin", ADMIN_LOCAL).await.0, 200);
    }

    // No directory ever configured: the same rule, and an ordinary second
    // local administrator lets the first go.
    let server = Server::start().await;
    let admin = server.token("admin", ADMIN_LOCAL).await;
    let admin_path = format!("/api/users/{}", server.user("admin").unwrap().id);
    let (status, _) = server
        .api("PUT", &admin_path, &admin, Some(json!({"role": "user"})))
        .await;
    assert_eq!(status, 409);
    server.add_user(
        "root",
        Some("root-local-password"),
        AuthSource::Local,
        "admin",
    );
    let (status, body) = server
        .api("PUT", &admin_path, &admin, Some(json!({"role": "user"})))
        .await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test]
async fn an_administrator_makes_a_local_account_a_directory_account() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, false);
    // An account an earlier version left local.
    server.add_user("bob", Some(BOB_LOCAL), AuthSource::Local, "user");
    let bob = server.token("bob", BOB_LOCAL).await;
    let admin = server.token("admin", ADMIN_LOCAL).await;
    let bob_path = format!("/api/users/{}", server.user("bob").unwrap().id);
    let change = json!({"auth_source": "ldap"});

    let (status, _) = server
        .api("PUT", &bob_path, &bob, Some(change.clone()))
        .await;
    assert_eq!(status, 401, "not something a user does for himself");
    let (status, _) = server
        .api(
            "PUT",
            &bob_path,
            &admin,
            Some(json!({"auth_source": "ldap", "password": "x-new-password"})),
        )
        .await;
    assert_eq!(status, 400, "a directory account takes no local password");
    assert_eq!(server.source("bob"), Some(AuthSource::Local));

    let (status, body) = server.api("PUT", &bob_path, &admin, Some(change)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["auth_source"], "ldap");
    assert_eq!(
        server.audit("login_source_changed"),
        vec![(
            "bob".to_string(),
            json!({"from": "local", "to": "ldap", "cause": "administrator"})
        )]
    );
    assert_eq!(server.login("bob", BOB_LOCAL).await.0, 401);
    assert_eq!(server.login("bob", BOB_DIRECTORY).await.0, 200);
}

#[tokio::test]
async fn only_administrators_read_the_sign_in_log() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);
    server.add_user("bob", Some(BOB_LOCAL), AuthSource::Local, "user");
    server.add_user(
        "carol",
        Some("carol-local-password"),
        AuthSource::Local,
        "user",
    );
    // Sign-in entries of every kind: a refusal, a source change, local
    // sign-ins beside the directory, a new directory account.
    assert_eq!(server.login("bob", "wrong-password").await.0, 401);
    let carol = server.token("carol", "carol-local-password").await;
    let alice = server.token("alice", ALICE_DIRECTORY).await;
    let admin = server.token("admin", ADMIN_LOCAL).await;
    // And one synchronization entry, the first of its log.
    let sync = server
        .state
        .db
        .insert_audit_log("sync_cycle", None, None, None, None, Some("ok"), true)
        .unwrap();
    assert_eq!(sync, 1, "sign-in entries take no id of the audit log");

    let actions = |body: &Value| -> Vec<String> {
        body["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["action"].as_str().unwrap().to_string())
            .collect()
    };
    let (status, body) = server.api("GET", "/api/audit/sign-in", &admin, None).await;
    assert_eq!(status, 200, "{body}");
    let seen = actions(&body);
    for action in [
        "login_refused_directory",
        "login_source_changed",
        "login_local_fallback",
    ] {
        assert!(
            seen.iter().any(|a| a == action),
            "admin sees {action}: {seen:?}"
        );
    }
    assert!(!seen.iter().any(|a| a == "sync_cycle"), "{seen:?}");
    assert!(body["entries"]
        .as_array()
        .unwrap()
        .iter()
        .all(|entry| entry["repo_id"].is_null() && entry["success"] == true));
    let (status, body) = server
        .api(
            "GET",
            "/api/audit/sign-in?action=login_refused_directory&limit=1&page=1",
            &admin,
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(actions(&body), vec!["login_refused_directory".to_string()]);
    assert_eq!(body["total"], 1, "{body}");
    let (status, body) = server
        .api("GET", "/api/audit/sign-in?repo_id=A", &admin, None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["total"], 0, "sign-in entries belong to no repository");
    // The audit log is the synchronization history, for administrators too.
    let (status, body) = server.api("GET", "/api/audit", &admin, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(actions(&body), vec!["sync_cycle".to_string()]);

    for token in [&carol, &alice] {
        let (status, body) = server.api("GET", "/api/audit/sign-in", token, None).await;
        assert_eq!(status, 403, "{body}");
        assert!(!body.to_string().contains("bob"), "{body}");
        let (status, body) = server.api("GET", "/api/audit", token, None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(actions(&body), vec!["sync_cycle".to_string()]);
        assert_eq!(body["total"], 1);
        assert!(!body.to_string().contains("bob"), "{body}");
        // Asking for a sign-in action by name gives nothing either.
        for action in [
            "login_refused_directory",
            "login_local_fallback",
            "ldap_attribute_choice",
        ] {
            let (status, body) = server
                .api("GET", &format!("/api/audit?action={action}"), token, None)
                .await;
            assert_eq!(status, 200);
            assert_eq!(body["total"], 0, "{action}: {body}");
        }
    }
}

// ---------------------------------------------------------------------------
// Review corrections: one answer and one comparison per refusal, nothing a
// non-administrator can watch, sessions, aliases and names with spaces.
// ---------------------------------------------------------------------------

/// Sign in and count the password comparisons the attempt made.
async fn login_counted(server: &Server, name: &str, password: &str) -> ((u16, Value), u64) {
    let before = reposync_web::api::auth::password_checks_on_this_thread();
    let answer = server.login(name, password).await;
    let checks = reposync_web::api::auth::password_checks_on_this_thread() - before;
    (answer, checks)
}

#[tokio::test]
async fn every_refusal_answers_the_same_after_exactly_one_password_comparison() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.add_user(
        "carol",
        Some("carol-local-password"),
        AuthSource::Local,
        "user",
    );
    server.add_user(
        "dave",
        Some("dave-local-password"),
        AuthSource::Local,
        "user",
    );
    let dave_id = server.user("dave").unwrap().id;
    server
        .state
        .db
        .set_user_access(
            &dave_id,
            &AccessUpdate {
                enabled: Some(false),
                ..AccessUpdate::default()
            },
        )
        .unwrap();
    server.add_user(
        "erin",
        Some("erin-local-password"),
        AuthSource::Ldap,
        "user",
    );
    server.add_user("bob", Some(BOB_LOCAL), AuthSource::Local, "user");

    let (ordinary, checks) = login_counted(&server, "admin", "wrong-password").await;
    assert_eq!(ordinary.0, 401);
    assert_eq!(checks, 1);

    let classes: &[(&str, &str)] = &[
        ("nobody", "wrong-password"),
        // A case variant of a local name, with that account's password.
        ("CAROL", "carol-local-password"),
        // A disabled account: a wrong password, and its own password too.
        ("dave", "wrong-password"),
        // A directory account, with its stored hash's password.
        ("erin", "erin-local-password"),
        ("admin", ""),
    ];
    // Directory sign-in off, then on with a service account.
    for name_password in classes {
        let (name, password) = *name_password;
        let (answer, checks) = login_counted(&server, name, password).await;
        assert_eq!(answer, ordinary, "directory off: {name}");
        assert_eq!(checks, 1, "directory off: {name}");
    }
    server.enable_directory(&directory, true);
    for (name, password) in classes
        .iter()
        .copied()
        .chain([("alice", "wrong-password"), ("bob", BOB_LOCAL)])
    {
        let (answer, checks) = login_counted(&server, name, password).await;
        assert_eq!(answer, ordinary, "directory on: {name}");
        assert_eq!(checks, 1, "directory on: {name}");
    }

    // The disabled account hears why only after its correct password.
    let (answer, checks) = login_counted(&server, "dave", "dave-local-password").await;
    assert_eq!(answer.0, 401);
    assert_ne!(answer, ordinary);
    assert!(answer.1.to_string().contains("disabled"), "{}", answer.1);
    assert_eq!(checks, 1);
}

#[tokio::test]
async fn a_non_administrator_sees_nothing_move_when_someone_signs_in_wrongly() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);
    server.add_user(
        "carol",
        Some("carol-local-password"),
        AuthSource::Local,
        "user",
    );
    server.add_user(
        "erin",
        Some("erin-local-password"),
        AuthSource::Ldap,
        "user",
    );
    server.add_user("bob", Some(BOB_LOCAL), AuthSource::Local, "user");
    server.add_user("dan", Some("dan-local-password"), AuthSource::Local, "user");
    server
        .state
        .db
        .insert_audit_log("sync_cycle", None, None, None, None, Some("boom"), false)
        .unwrap();
    let carol = server.token("carol", "carol-local-password").await;

    // Everything carol can read that a sign-in could move: the error
    // count, its time and acknowledgement boundary, and the whole audit
    // list with its ids and total.
    let view = || async {
        let (status, body) = server.api("GET", "/api/status", &carol, None).await;
        assert_eq!(status, 200, "{body}");
        let (status, audit) = server.api("GET", "/api/audit", &carol, None).await;
        assert_eq!(status, 200, "{audit}");
        json!({
            "through_id": body["error_observation"]["through_id"],
            "total_errors": body["total_errors"],
            "last_error_at": body["last_error_at"],
            "audit": audit,
        })
    };
    let mut before = view().await;
    assert_eq!(before["total_errors"], 1);
    let mut last_id = before["audit"]["entries"][0]["id"].as_i64().unwrap();

    // After an attempt nothing moved; a synchronization entry written next
    // takes the very next id, so no gap tells that the attempt wrote
    // anything, and the list is the one before with that entry on top.
    let attempt =
        |name: &'static str, password: &'static str, step: &'static str, before: Value| {
            let server = &server;
            let view = &view;
            async move {
                assert_eq!(server.login(name, password).await.0, 401, "{step}");
                assert_eq!(view().await, before, "{step}: the attempt moved something");
                let id = server
                    .state
                    .db
                    .insert_audit_log("sync_cycle", None, None, None, None, Some(step), true)
                    .unwrap();
                let after = view().await;
                let mut expected = before.clone();
                let entries = expected["audit"]["entries"].as_array_mut().unwrap();
                entries.insert(0, after["audit"]["entries"][0].clone());
                expected["audit"]["total"] = json!(entries.len());
                expected["through_id"] = json!(id.to_string());
                assert_eq!(after, expected, "{step}");
                assert_eq!(after["audit"]["entries"][0]["details"], step);
                (after, id)
            }
        };
    let classes: [(&str, &str, &str); 7] = [
        ("nobody", "wrong-password", "unknown name"),
        (
            "admin",
            "wrong-password",
            "local administrator, wrong password",
        ),
        ("erin", "wrong-password", "stored directory account"),
        // Becomes a directory account: a refusal and a source change.
        ("bob", "wrong-password", "local account the directory has"),
        ("BOB", BOB_LOCAL, "case variant of a directory account"),
        (
            "Dan",
            "dan-local-password",
            "case variant of a local account",
        ),
        ("nobody", "", "empty password"),
    ];
    for (name, password, step) in classes {
        let (after, id) = attempt(name, password, step, before.clone()).await;
        assert_eq!(id, last_id + 1, "{step}: no gap");
        last_id = id;
        before = after;
    }
    assert_eq!(server.source("bob"), Some(AuthSource::Ldap));
    directory.stop().await;
    for (name, step) in [
        ("erin", "directory down: directory account"),
        ("bob", "directory down: account made a directory one"),
        ("admin", "directory down: local administrator"),
        ("nobody", "directory down: unknown name"),
    ] {
        let (after, id) = attempt(name, "wrong-password", step, before.clone()).await;
        assert_eq!(id, last_id + 1, "{step}: no gap");
        last_id = id;
        before = after;
    }
    assert_eq!(before["total_errors"], 1);
    assert!(!server.audit("login_refused_directory").is_empty());
    assert!(!server.audit("login_source_changed").is_empty());
}

#[tokio::test]
async fn sessions_end_when_an_account_becomes_a_directory_account() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    // Without a service account a refused bind says nothing about the
    // name, so the local accounts below sign in with their local password.
    server.enable_directory(&directory, false);
    server.add_user("bob", Some(BOB_LOCAL), AuthSource::Local, "user");
    server.add_user(
        "carol",
        Some("carol-local-password"),
        AuthSource::Local,
        "user",
    );
    let admin = server.token("admin", ADMIN_LOCAL).await;
    let me = |token: String| {
        let server = &server;
        async move { server.api("GET", "/api/auth/me", &token, None).await.0 }
    };

    // An administrator's switch.
    let carol = server.token("carol", "carol-local-password").await;
    assert_eq!(me(carol.clone()).await, 200);
    let carol_path = format!("/api/users/{}", server.user("carol").unwrap().id);
    let (status, _) = server
        .api(
            "PUT",
            &carol_path,
            &admin,
            Some(json!({"auth_source": "ldap"})),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(me(carol).await, 401);

    // The directory signs bob in: his local session ends, the new one works.
    let bob_local = server.token("bob", BOB_LOCAL).await;
    assert_eq!(me(bob_local.clone()).await, 200);
    let bob_directory = server.token("bob", BOB_DIRECTORY).await;
    assert_eq!(server.source("bob"), Some(AuthSource::Ldap));
    assert_eq!(me(bob_local).await, 401);
    assert_eq!(me(bob_directory).await, 200);
    assert_eq!(me(admin).await, 200);
}

#[tokio::test]
async fn a_disabled_account_keeps_no_session() {
    let server = Server::start().await;
    server.add_user(
        "carol",
        Some("carol-local-password"),
        AuthSource::Local,
        "user",
    );
    server.add_user("dan", Some("dan-local-password"), AuthSource::Local, "user");
    let admin = server.token("admin", ADMIN_LOCAL).await;
    let carol = server.token("carol", "carol-local-password").await;
    let reads = |token: String| {
        let server = &server;
        async move {
            (
                server.api("GET", "/api/auth/me", &token, None).await.0,
                server.api("GET", "/api/status", &token, None).await.0,
            )
        }
    };
    assert_eq!(reads(carol.clone()).await, (200, 200));

    // Disabled by an administrator: the sessions end.
    let carol_id = server.user("carol").unwrap().id;
    let (status, _) = server
        .api("DELETE", &format!("/api/users/{carol_id}"), &admin, None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(reads(carol).await, (401, 401));

    // A session left behind for a disabled or a removed account, as an
    // earlier version could leave it, signs nobody in either.
    let dan = server.token("dan", "dan-local-password").await;
    let dan_id = server.user("dan").unwrap().id;
    server
        .state
        .db
        .conn()
        .execute("UPDATE users SET enabled = 0 WHERE id = ?1", [&dan_id])
        .unwrap();
    assert_eq!(reads(dan.clone()).await, (401, 401));
    server
        .state
        .db
        .conn()
        .execute("DELETE FROM users WHERE id = ?1", [&dan_id])
        .unwrap();
    assert_eq!(reads(dan).await, (401, 401));
    assert_eq!(reads(admin).await, (200, 200));
}

#[tokio::test]
async fn the_directorys_own_name_for_an_entry_closes_that_local_account_too() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);
    // The filter finds bob's entry also under another name.
    directory.add_alias("robert", "bob");
    server.add_user("bob", Some(BOB_LOCAL), AuthSource::Local, "user");

    let ordinary = ordinary_refusal(&server).await;
    assert_eq!(server.login("robert", "wrong-password").await, ordinary);
    assert_eq!(server.source("bob"), Some(AuthSource::Ldap));
    assert_eq!(
        server.audit("login_source_changed"),
        vec![(
            "bob".to_string(),
            json!({"from": "local", "to": "ldap", "cause": "directory_rejected"})
        )]
    );
    directory.stop().await;
    assert_eq!(server.login("bob", BOB_LOCAL).await, ordinary);
}

#[tokio::test]
async fn spaces_around_a_typed_name_are_dropped_and_never_stored() {
    let server = Server::start().await;
    let directory = FakeDirectory::start(people()).await;
    server.enable_directory(&directory, true);

    let (status, body) = server.login("  alice ", ALICE_DIRECTORY).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["user"]["username"], "alice");
    assert_eq!(server.login("alice", ALICE_DIRECTORY).await.0, 200);
    assert_eq!(server.state.db.count_users().unwrap(), 2);
    assert_eq!(server.login(" admin", ADMIN_LOCAL).await.0, 200);

    let admin = server.token("admin", ADMIN_LOCAL).await;
    let (status, _) = server
        .api(
            "POST",
            "/api/users",
            &admin,
            Some(json!({
                "username": " carol", "display_name": "Carol", "email": "c@local.invalid",
                "password": "carol-local-password",
            })),
        )
        .await;
    assert_eq!(status, 400);
}
