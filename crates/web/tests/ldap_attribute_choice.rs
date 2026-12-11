//! LDAP logins whose directory entry has several values of an attribute, or
//! none: one local account, one stable email, and an audit entry per choice.
//!
//! The directory is not contacted. Each login below is what
//! `LdapConfig::authenticate` does after a successful bind: read the stored
//! account, pick the attributes with it, then provision.

use reposync_core::db::Database;
use reposync_core::ldap_auth::LdapUser;
use reposync_core::models::User;
use reposync_web::api::auth::{ldap_attribute_context, provision_ldap_user};

fn database() -> Database {
    let db = Database::in_memory().expect("db");
    db.initialize().expect("init");
    db
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| v.to_string()).collect()
}

/// One successful LDAP login as `typed`, for an entry with these values.
fn login(
    db: &Database,
    typed: &str,
    display_names: &[&str],
    mails: &[&str],
    domain: Option<&str>,
) -> User {
    let (local_user, context) = ldap_attribute_context(db, typed, domain).unwrap_or_else(|_| {
        panic!("context for {typed}");
    });
    let ldap_user = LdapUser::from_values(
        typed,
        &strings(display_names),
        &strings(mails),
        &[],
        &context,
    );
    provision_ldap_user(db, local_user, &ldap_user).unwrap_or_else(|_| {
        panic!("provision {typed}");
    })
}

fn choices(db: &Database) -> Vec<serde_json::Value> {
    let (mut rows, _) = db
        .list_sign_in_audit(None, Some("ldap_attribute_choice"), 100, 0)
        .expect("sign-in log");
    rows.reverse();
    rows.into_iter()
        .map(|row| {
            let mut details: serde_json::Value =
                serde_json::from_str(row.details.as_deref().expect("details")).expect("json");
            details["author"] = serde_json::json!(row.author);
            details
        })
        .collect()
}

#[test]
fn two_mail_values_and_case_variants_give_one_user_with_one_email() {
    let db = database();
    let domain = Some("lab.invalid");

    // The server may return the values in any order, and the name may be
    // typed in any case.
    let first = login(
        &db,
        "twomail",
        &["Two Mail"],
        &["twomail.b@lab.invalid", "twomail.a@lab.invalid"],
        domain,
    );
    let second = login(
        &db,
        "twomail",
        &["Two Mail"],
        &["twomail.a@lab.invalid", "twomail.b@lab.invalid"],
        domain,
    );
    let third = login(
        &db,
        "TWOMAIL",
        &["Two Mail"],
        &["twomail.b@lab.invalid", "twomail.a@lab.invalid"],
        domain,
    );

    assert_eq!(db.count_users().unwrap(), 1);
    for user in [&first, &second, &third] {
        assert_eq!(user.id, first.id);
        assert_eq!(user.username, "twomail");
        assert_eq!(user.email, "twomail.a@lab.invalid");
        assert_eq!(user.display_name, "Two Mail");
        assert_eq!(user.role, "user");
    }

    let audit = choices(&db);
    assert_eq!(audit.len(), 3);
    assert_eq!(
        audit[0],
        serde_json::json!({
            "attribute": "email",
            "values": 2,
            "chosen": "twomail.a@lab.invalid",
            "reason": "lowest_value",
            "author": "twomail",
        })
    );
    for later in &audit[1..] {
        assert_eq!(later["reason"], "kept_stored");
        assert_eq!(later["chosen"], "twomail.a@lab.invalid");
    }
}

#[test]
fn a_stored_email_is_kept_while_the_directory_still_has_it() {
    let db = database();
    // Stored before a lower value was added to the entry.
    let first = login(&db, "kept", &["Kept"], &["kept.z@lab.invalid"], None);
    assert_eq!(first.email, "kept.z@lab.invalid");
    assert!(choices(&db).is_empty());

    let second = login(
        &db,
        "kept",
        &["Kept"],
        &["kept.a@lab.invalid", "kept.z@lab.invalid"],
        None,
    );
    assert_eq!(second.email, "kept.z@lab.invalid");

    // Once the directory drops it, the lowest remaining value is taken.
    let third = login(
        &db,
        "kept",
        &["Kept"],
        &["kept.m@lab.invalid", "kept.b@lab.invalid"],
        None,
    );
    assert_eq!(third.email, "kept.b@lab.invalid");
    assert_eq!(db.count_users().unwrap(), 1);
}

#[test]
fn a_missing_mail_logs_in_with_the_commit_attribution_address() {
    let db = database();
    let user = login(&db, "NoMail", &["No Mail"], &[], Some("lab.invalid"));
    assert_eq!(user.username, "nomail");
    assert_eq!(user.email, "nomail@lab.invalid");
    assert_eq!(user.role, "user");
    let again = login(&db, "nomail", &["No Mail"], &[], Some("lab.invalid"));
    assert_eq!(again.id, user.id);
    assert_eq!(again.email, "nomail@lab.invalid");
    assert_eq!(db.count_users().unwrap(), 1);

    let audit = choices(&db);
    assert_eq!(audit.len(), 2);
    assert_eq!(
        audit[0],
        serde_json::json!({
            "attribute": "email",
            "values": 0,
            "chosen": "nomail@lab.invalid",
            "reason": "email_domain_fallback",
            "author": "nomail",
        })
    );
}

#[test]
fn a_missing_mail_without_a_domain_is_empty_but_never_blanks_a_stored_email() {
    let db = database();
    let fresh = login(&db, "blank", &[], &[], None);
    assert_eq!(fresh.email, "");
    assert_eq!(fresh.display_name, "blank");
    let audit = choices(&db);
    assert_eq!(audit.len(), 2);
    assert_eq!(audit[0]["attribute"], "email");
    assert_eq!(audit[0]["reason"], "empty");
    assert_eq!(audit[1]["attribute"], "display_name");
    assert_eq!(audit[1]["reason"], "username");

    let had = login(&db, "had", &["Had Mail"], &["had@lab.invalid"], None);
    assert_eq!(had.email, "had@lab.invalid");
    let after = login(&db, "had", &["Had Mail"], &[], None);
    assert_eq!(after.id, had.id);
    assert_eq!(after.email, "had@lab.invalid");
}

#[test]
fn an_existing_row_keeps_its_name_role_and_state() {
    let db = database();
    let now = chrono::Utc::now().to_rfc3339();
    db.insert_user(&User {
        id: "legacy".into(),
        username: "Alice".into(),
        display_name: "Alice".into(),
        email: "alice@lab.invalid".into(),
        password_hash: "x".into(),
        auth_source: Default::default(),
        role: "admin".into(),
        enabled: true,
        created_at: now.clone(),
        updated_at: now,
    })
    .unwrap();

    let user = login(
        &db,
        "alice",
        &["Alice Lab"],
        &["alice@lab.invalid"],
        Some("lab.invalid"),
    );
    assert_eq!(user.id, "legacy");
    assert_eq!(user.username, "Alice");
    assert_eq!(user.role, "admin");
    assert_eq!(user.display_name, "Alice Lab");
    assert_eq!(db.count_users().unwrap(), 1);
    assert!(choices(&db).is_empty());
}
