//! Saved sessions, history pages and private preferences.
use super::*;

pub(super) fn sessions_list(req: Request) -> (UiReply, i32) {
    if let Err(e) = check_scope(&req) {
        return *e;
    }
    let limit = req.limit.unwrap_or(20);
    if limit == 0 || limit > MAX_LIST_LIMIT {
        return err(
            req.id.clone(),
            "invalid_limit",
            format!("limit must be 1..={MAX_LIST_LIMIT}"),
            false,
            2,
        );
    }
    let cursor = req.cursor.as_deref().unwrap_or("0").to_string();
    if cursor.len() > MAX_CURSOR || !cursor.chars().all(|c| c.is_ascii_digit()) {
        return err(
            req.id.clone(),
            "invalid_cursor",
            "cursor must be a decimal offset".into(),
            false,
            2,
        );
    }
    let offset: usize = match cursor.parse() {
        Ok(v) => v,
        Err(_) => {
            return err(
                req.id.clone(),
                "invalid_cursor",
                "cursor offset is out of range".into(),
                false,
                2,
            )
        }
    };
    let Ok(root) = config_root(&req) else {
        return err(
            req.id.clone(),
            "config",
            "configuration root unavailable".into(),
            false,
            2,
        );
    };
    match workspace::page(&root, req.cwd.as_deref(), offset, limit) {
        Ok(data) => ok(req.id, data),
        Err(e) => err(req.id, "session", e.to_string(), false, 2),
    }
}

pub(super) fn sessions_get(req: Request) -> (UiReply, i32) {
    if let Err(e) = check_scope(&req) {
        return *e;
    }
    let Ok(session) = parse_session(&req) else {
        return err(
            req.id,
            "missing_session",
            "operation requires session".into(),
            false,
            2,
        );
    };
    let Ok(root) = config_root(&req) else {
        return err(
            req.id,
            "config",
            "configuration root unavailable".into(),
            false,
            2,
        );
    };
    if req
        .data
        .as_ref()
        .is_some_and(|v| v["managed_evidence"] == 1)
    {
        return match managed::evidence(&req, &session, &root) {
            Some(data) => ok(req.id, data),
            None => err(req.id, "unverified", "journal unavailable".into(), false, 4),
        };
    }
    match crate::session::sessions_list::get_session(&session, &root) {
        Ok(Some(mut summary)) => match workspace::activity(&root, &summary.id) {
            Ok(activity) => {
                summary.last_activity = activity;
                ok(req.id, serde_json::to_value(summary).unwrap_or_default())
            }
            Err(e) => err(req.id, "session", e.to_string(), false, 2),
        },
        Ok(None) => err(
            req.id,
            "session_not_found",
            format!("no session stored for {}", session.id),
            false,
            2,
        ),
        Err(e) => err(req.id, "session", e.to_string(), false, 2),
    }
}

pub(super) fn history_page(req: Request) -> (UiReply, i32) {
    if let Err(e) = check_scope(&req) {
        return *e;
    }
    let Ok(session) = parse_session(&req) else {
        return err(
            req.id,
            "missing_session",
            "operation requires session".into(),
            false,
            2,
        );
    };
    let Ok(root) = config_root(&req) else {
        return err(
            req.id,
            "config",
            "configuration root unavailable".into(),
            false,
            2,
        );
    };
    let mode = match req.mode.as_deref() {
        Some("tail") => crate::session::history_page::PageMode::Tail,
        Some("before") => crate::session::history_page::PageMode::Before,
        Some("after") => crate::session::history_page::PageMode::After,
        Some("last_prompt") => crate::session::history_page::PageMode::LastPrompt,
        _ => {
            return err(
                req.id,
                "invalid_mode",
                "history.page requires mode tail|before|after|last_prompt".into(),
                false,
                2,
            )
        }
    };
    if let Some(cursor) = &req.cursor {
        if cursor.len() > MAX_CURSOR {
            return err(
                req.id.clone(),
                "stale_cursor",
                "cursor is too long".into(),
                false,
                2,
            );
        }
    }
    let page_req = crate::session::history_page::PageRequest {
        session,
        config_root: root,
        branch: req.branch.clone(),
        mode,
        cursor: req.cursor.clone(),
        byte_limit: req.byte_limit.unwrap_or(4096),
    };
    match crate::session::history_page::page_history(&page_req) {
        Ok(page) => ok(req.id, serde_json::to_value(page).unwrap_or_default()),
        Err(crate::session::history_page::PageError::StaleCursor) => err(
            req.id,
            "stale_cursor",
            "cursor does not match the current journal, generation, or revision".into(),
            false,
            2,
        ),
        Err(e) => err(req.id, "history", e.to_string(), false, 2),
    }
}

pub(super) fn prefs_read(req: Request) -> (UiReply, i32) {
    let Ok(root) = config_root(&req) else {
        return err(
            req.id,
            "config",
            "configuration root unavailable".into(),
            false,
            2,
        );
    };
    match crate::ui_prefs::read_prefs(&root) {
        Ok((data, revision)) => ok(
            req.id,
            serde_json::json!({ "revision": revision, "data": data }),
        ),
        Err(crate::ui_prefs::PrefsError::Symlink) => err(
            req.id,
            "prefs_symlink",
            "preferences path is a symlink".into(),
            false,
            2,
        ),
        Err(crate::ui_prefs::PrefsError::Unreadable(_)) => err(
            req.id,
            "prefs_unreadable",
            "stored preferences could not be read".into(),
            false,
            2,
        ),
        Err(e) => err(req.id, "prefs", e.to_string(), false, 2),
    }
}

pub(super) fn prefs_write(req: Request) -> (UiReply, i32) {
    let Ok(root) = config_root(&req) else {
        return err(
            req.id,
            "config",
            "configuration root unavailable".into(),
            false,
            2,
        );
    };
    let Some(revision) = req.revision else {
        return err(
            req.id,
            "missing_revision",
            "prefs.write requires revision".into(),
            false,
            2,
        );
    };
    let Some(data) = req.data.clone() else {
        return err(
            req.id,
            "missing_data",
            "prefs.write requires data".into(),
            false,
            2,
        );
    };
    let prefs: crate::ui_prefs::PrefsData = match serde_json::from_value(data) {
        Ok(p) => p,
        Err(e) => {
            return err(
                req.id,
                "invalid_prefs",
                format!("invalid preferences: {e}"),
                false,
                2,
            )
        }
    };
    match crate::ui_prefs::write_prefs(&root, prefs, revision) {
        Ok(next) => ok(req.id, serde_json::json!({ "revision": next })),
        Err(crate::ui_prefs::PrefsError::StaleRevision { current }) => err(
            req.id,
            "stale_revision",
            format!("stale revision; current revision is {current}"),
            false,
            2,
        ),
        Err(crate::ui_prefs::PrefsError::Symlink) => err(
            req.id,
            "prefs_symlink",
            "preferences path is a symlink".into(),
            false,
            2,
        ),
        Err(crate::ui_prefs::PrefsError::Unreadable(_)) => err(
            req.id,
            "prefs_unreadable",
            "stored preferences could not be read".into(),
            false,
            2,
        ),
        Err(e) => err(req.id, "prefs", e.to_string(), false, 2),
    }
}
