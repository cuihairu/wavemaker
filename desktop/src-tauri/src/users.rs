//! Tauri commands for login, sessions and user management (WM-0607).
//!
//! The engine-side decision functions live in `authz.rs`; these commands
//! hold the app state (current session, users file path) and turn authz
//! results into JSON for the webview. Every error is a named string the
//! UI renders verbatim — never a silent failure.
//!
//! User management is itself admin-gated through the same engine-side
//! matrix every other command consults (ADR-009 decision 5).

use std::path::PathBuf;
use std::sync::Mutex;

use serde::Serialize;
use tauri::{AppHandle, Manager, State};

use crate::authz::{self, Action, AuthzError, Role, Session};

/// Shared authz state: the logged-in session (if any) and a lock that
/// serializes the read-modify-write cycle on `users.json`. Credentials
/// are never kept here — only identity and role.
#[derive(Default)]
pub struct AuthzState {
    session: Mutex<Option<Session>>,
    users_lock: Mutex<()>,
}

/// Turn an engine error into a stable code for the webview. Details go
/// to stderr (server logs), never to the front-end or the audit trail.
pub(crate) fn authz_error(err: AuthzError) -> String {
    eprintln!("[authz] internal detail: {err:?}");
    format!("AUTH_{}", err.code())
}

/// Turn an internal I/O error into a stable code for the webview.
pub(crate) fn internal_error(code: &str, err: impl std::fmt::Debug) -> String {
    eprintln!("[{code}] internal detail: {err:?}");
    code.to_string()
}

/// The app's data directory, created lazily — shared by `users.json`
/// and the audit trail (`audit.jsonl`).
pub(crate) fn app_data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| internal_error("APP_DATA_UNAVAILABLE", e))?;
    std::fs::create_dir_all(&dir).map_err(|e| internal_error("APP_DATA_UNAVAILABLE", e))?;
    Ok(dir)
}

/// Where `users.json` lives. A missing file is honestly "no users"
/// (see authz::load_users).
fn users_path(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(app_data_dir(app)?.join("users.json"))
}

/// Who is logged in and with which role — serialized for the webview.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionInfo {
    pub username: String,
    pub role: String,
}

impl SessionInfo {
    fn from_session(session: &Session) -> Self {
        SessionInfo {
            username: session.username.clone(),
            role: session.role.as_str().to_string(),
        }
    }
}

/// One permission-matrix row for the webview: the action, whether each
/// role may perform it (ordered viewer/operator/admin) and the minimum
/// role label used to explain a denial.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MatrixRow {
    pub action: String,
    pub viewer: bool,
    pub operator: bool,
    pub admin: bool,
    pub minimum_role: Option<String>,
}

/// The whole permission matrix (ADR-009 decision 3) — the webview renders
/// this table verbatim from the engine's single source of truth.
#[tauri::command]
pub fn permission_matrix() -> Vec<MatrixRow> {
    authz::permission_matrix()
        .iter()
        .map(|entry| MatrixRow {
            action: entry.action.as_str().to_string(),
            viewer: authz::allowed(Role::Viewer, entry.action),
            operator: authz::allowed(Role::Operator, entry.action),
            admin: authz::allowed(Role::Admin, entry.action),
            minimum_role: entry.minimum_role.map(|r| r.as_str().to_string()),
        })
        .collect()
}

/// Who is currently logged in, or null.
#[tauri::command]
pub fn current_session(state: State<'_, AuthzState>) -> Option<SessionInfo> {
    state
        .session
        .lock()
        .unwrap()
        .as_ref()
        .map(SessionInfo::from_session)
}

/// Log in against `users.json`. Unknown user and wrong password are
/// distinct named errors; success stores identity and role only — never
/// the password. An empty store bootstraps: the first login creates the
/// first account as admin (otherwise a fresh install could never log
/// in, since creating a user needs an admin session).
#[tauri::command]
pub fn login(
    app: AppHandle,
    state: State<'_, AuthzState>,
    username: String,
    password: String,
) -> Result<SessionInfo, String> {
    let path = users_path(&app)?;
    let _guard = state.users_lock.lock().unwrap();
    let mut users = authz::load_users(&path).map_err(|e| internal_error("USERS_READ_FAILED", e))?;
    let (user, bootstrapped) =
        authz::authenticate_or_bootstrap(&mut users, &username, &password).map_err(authz_error)?;
    // Both first-run setup and legacy hash migration write the user file.
    let mut upgraded = false;
    if let Some(index) = users.iter().position(|u| u.username == user.username) {
        if users[index].needs_upgrade() && !bootstrapped {
            users[index].upgrade_password(&password);
            upgraded = true;
        }
    }
    if bootstrapped || upgraded {
        authz::save_users(&path, &users).map_err(|e| internal_error("USERS_WRITE_FAILED", e))?;
    }
    *state.session.lock().unwrap() = Some(Session {
        username: user.username.clone(),
        role: user.role,
    });
    Ok(SessionInfo {
        username: user.username,
        role: user.role.as_str().to_string(),
    })
}

/// Log out. Idempotent: logging out with no session is fine.
#[tauri::command]
pub fn logout(state: State<'_, AuthzState>) {
    *state.session.lock().unwrap() = None;
}

/// Gate a session-requiring action through the engine-side matrix, then
/// record the judged attempt (who / when / what, allowed or denied) in
/// the audit trail — the single chokepoint every gated command passes
/// through (WM-0608). Crate-visible so other shell commands (e.g.
/// spectrum save's `edit_config` gate) share the same trust boundary.
/// Fail-closed: an unwritable trail fails the command with a named
/// error rather than letting an action run unaudited.
pub(crate) fn authorize(
    app: &AppHandle,
    state: &AuthzState,
    action: Action,
    detail: &str,
) -> Result<Session, String> {
    let session = state.session.lock().unwrap().clone();
    let judged = match &session {
        None => Err("not_authenticated".to_string()),
        Some(session) => authz::gate(Some(session), action)
            .map(|_| session.clone())
            .map_err(|err| err.reason()),
    };
    let username = match &judged {
        Ok(session) => Some(session.username.clone()),
        // A denied attempt names its session; without a session there is
        // no operator to name.
        Err(_) => session.as_ref().map(|s| s.username.clone()),
    };
    let path = app_data_dir(app)?.join("audit.jsonl");
    crate::audit::record(&path, action, judged.is_ok(), username, detail)?;
    judged
}

/// List registered users (identity and role only — never hashes).
/// Admin-only via the matrix (`manage_users`).
#[tauri::command]
pub fn list_users(
    app: AppHandle,
    state: State<'_, AuthzState>,
) -> Result<Vec<SessionInfo>, String> {
    authorize(&app, &state, Action::ManageUsers, "list users")?;
    let path = users_path(&app)?;
    let _guard = state.users_lock.lock().unwrap();
    let users = authz::load_users(&path).map_err(|e| internal_error("USERS_READ_FAILED", e))?;
    Ok(users
        .iter()
        .map(|u| SessionInfo {
            username: u.username.clone(),
            role: u.role.as_str().to_string(),
        })
        .collect())
}

/// Create a user (admin-only). The password is hashed before it ever
/// reaches the file.
#[tauri::command]
pub fn create_user(
    app: AppHandle,
    state: State<'_, AuthzState>,
    username: String,
    password: String,
    role: String,
) -> Result<SessionInfo, String> {
    authorize(
        &app,
        &state,
        Action::ManageUsers,
        &format!("create user {username}"),
    )?;
    let role = parse_role(&role)?;
    let path = users_path(&app)?;
    let _guard = state.users_lock.lock().unwrap();
    let mut users = authz::load_users(&path).map_err(|e| internal_error("USERS_READ_FAILED", e))?;
    authz::add_user(&mut users, &username, &password, role).map_err(authz_error)?;
    authz::save_users(&path, &users).map_err(|e| internal_error("USERS_WRITE_FAILED", e))?;
    Ok(SessionInfo {
        username,
        role: role.as_str().to_string(),
    })
}

/// Delete a user (admin-only). Deleting your own account is refused —
/// that would lock the last admin out.
#[tauri::command]
pub fn delete_user(
    app: AppHandle,
    state: State<'_, AuthzState>,
    username: String,
) -> Result<(), String> {
    let session = authorize(
        &app,
        &state,
        Action::ManageUsers,
        &format!("delete user {username}"),
    )?;
    if session.username == username {
        return Err("cannot delete your own account".to_string());
    }
    let path = users_path(&app)?;
    let _guard = state.users_lock.lock().unwrap();
    let mut users = authz::load_users(&path).map_err(|e| internal_error("USERS_READ_FAILED", e))?;
    authz::can_remove_admin(&users, &username, None).map_err(authz_error)?;
    let before = users.len();
    users.retain(|u| u.username != username);
    if users.len() == before {
        return Err(authz_error(AuthzError::UnknownUser(username)));
    }
    authz::save_users(&path, &users).map_err(|e| internal_error("USERS_WRITE_FAILED", e))?;
    Ok(())
}

/// Change a user's role (admin-only).
#[tauri::command]
pub fn set_user_role(
    app: AppHandle,
    state: State<'_, AuthzState>,
    username: String,
    role: String,
) -> Result<(), String> {
    let session = authorize(
        &app,
        &state,
        Action::ManageUsers,
        &format!("set role of {username} to {role}"),
    )?;
    let role = parse_role(&role)?;
    if session.username == username && role != Role::Admin {
        return Err(authz_error(AuthzError::SelfDemotion));
    }
    let path = users_path(&app)?;
    let _guard = state.users_lock.lock().unwrap();
    let mut users = authz::load_users(&path).map_err(|e| internal_error("USERS_READ_FAILED", e))?;
    authz::can_remove_admin(&users, &username, Some(role)).map_err(authz_error)?;
    let user = users
        .iter_mut()
        .find(|u| u.username == username)
        .ok_or_else(|| authz_error(AuthzError::UnknownUser(username)))?;
    user.role = role;
    authz::save_users(&path, &users).map_err(|e| internal_error("USERS_WRITE_FAILED", e))?;
    Ok(())
}

fn parse_role(role: &str) -> Result<Role, String> {
    match role {
        "viewer" => Ok(Role::Viewer),
        "operator" => Ok(Role::Operator),
        "admin" => Ok(Role::Admin),
        _ => Err("AUTH_INVALID_ROLE".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_rows_mirror_the_engine_matrix() {
        let rows = permission_matrix();
        assert_eq!(rows.len(), 7);
        assert_eq!(rows[0].action, "view");
        assert!(rows[0].viewer && rows[0].operator && rows[0].admin);
        assert_eq!(rows[0].minimum_role, None);
        let stop = rows.iter().find(|r| r.action == "stop_swell").unwrap();
        assert!(!stop.viewer && stop.operator && stop.admin);
        assert_eq!(stop.minimum_role.as_deref(), Some("operator"));
        let edit = rows.iter().find(|r| r.action == "edit_config").unwrap();
        assert!(!edit.viewer && !edit.operator && edit.admin);
        assert_eq!(edit.minimum_role.as_deref(), Some("admin"));
    }

    #[test]
    fn parse_role_accepts_exactly_three_roles() {
        assert_eq!(parse_role("viewer").unwrap(), Role::Viewer);
        assert_eq!(parse_role("operator").unwrap(), Role::Operator);
        assert_eq!(parse_role("admin").unwrap(), Role::Admin);
        assert!(parse_role("root").is_err());
    }
}
