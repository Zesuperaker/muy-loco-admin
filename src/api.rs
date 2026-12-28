//! JSON API handlers.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{FromRequestParts, Path, Query, Request, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header, request::Parts},
    middleware::{Next, from_fn},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{StreamExt, stream};
use loco_rs::{app::AppContext, auth::session::Session};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue};
use tokio::time::{Instant, timeout, timeout_at};

use crate::{
    auth::{AdminAuth, AdminUser, LoginMethod, UserRoles},
    error::{AdminError, AdminResult},
    meta::{Capabilities, ModelMeta},
    query::{ListParams, MAX_PER_PAGE},
    resource::{Choice, Count, CsvStream, Page, Record, Resource},
    roles::{self, Access, Role, RoleInput},
    session,
    value::ClientJson,
};

/// Header every mutating request must carry. Browsers only let another
/// origin set it after a CORS preflight the admin never approves, so other
/// sites cannot send writes with the user's session cookie.
pub const CSRF_HEADER: &str = "x-requested-with";
/// Expected value of [`CSRF_HEADER`].
pub const CSRF_VALUE: &str = "muy-loco-admin";

const LOOKUP_LIMIT: u64 = 20;
const MAX_LOOKUP_LIMIT: u64 = 100;

pub(crate) struct Model {
    pub resource: Arc<dyn Resource>,
    /// Metadata with relations resolved against the other registered models.
    pub meta: ModelMeta,
}

pub(crate) struct Inner {
    /// Target of the UI's "Visit site" link; `None` hides it.
    pub site_url: Option<String>,
    pub export_idle_timeout: Duration,
    pub export_timeout: Duration,
    pub base_path: String,
    pub auth: Arc<dyn AdminAuth>,
    /// Where users' roles are kept, when roles are on.
    pub roles: Option<UserRoles>,
    pub models: Vec<Model>,
    pub ctx: AppContext,
}

#[derive(Clone)]
pub(crate) struct AdminState(pub Arc<Inner>);

/// An operation on a model.
#[derive(Clone, Copy)]
enum Operation<'a> {
    /// List, view and look up records.
    View,
    Create,
    Update,
    Delete,
    /// Download records as CSV.
    Export,
    /// Run the named custom action.
    Action(&'a str),
}

impl AdminState {
    fn model(&self, name: &str) -> Option<&Model> {
        self.0.models.iter().find(|m| m.meta.name == name)
    }

    /// Resolve `name`, checking that its [`ModelAdmin`](crate::ModelAdmin)
    /// allows `operation`, and so does the user's role if they have one.
    fn authorize(
        &self,
        access: &Access,
        name: &str,
        operation: Operation<'_>,
    ) -> AdminResult<&Model> {
        let model = self.model(name).ok_or(AdminError::NotFound)?;
        let caps = access.capabilities(&model.meta);
        let capable = match operation {
            Operation::View => caps.view,
            Operation::Create => caps.create,
            Operation::Update => caps.update,
            Operation::Delete => caps.delete,
            Operation::Export => caps.export,
            Operation::Action(action) => {
                if !model.meta.actions.iter().any(|a| a.name == action) {
                    return Err(AdminError::NotFound);
                }
                access.can_run(&model.meta, action)
            }
        };
        if !capable {
            return Err(AdminError::Forbidden);
        }
        Ok(model)
    }

    /// Fields of `model` the user may not set although the model allows it:
    /// for a user with a role, the users' role column and the other columns
    /// that decide who may use the admin.
    fn locked(&self, model: &Model, access: &Access) -> Vec<String> {
        match &self.0.roles {
            Some(roles) if !access.is_full() && roles.table == model.meta.table => {
                std::iter::once(&roles.column)
                    .chain(&roles.protected)
                    .cloned()
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// `model` as the user sees it, or `None` if they may not view it: with
    /// a role, its capabilities and actions are narrowed, locked fields are
    /// read-only, and links to models the role cannot view are dropped, so
    /// foreign keys to them are edited as plain values.
    fn visible<'a>(&self, model: &'a Model, access: &Access) -> Option<Cow<'a, ModelMeta>> {
        if access.is_full() {
            return Some(Cow::Borrowed(&model.meta));
        }
        let caps = access.capabilities(&model.meta);
        if !caps.view {
            return None;
        }
        let viewable = |name: &str| self.model(name).is_some_and(|m| access.can_view(&m.meta));
        let locked = self.locked(model, access);
        let mut meta = model.meta.clone();
        for field in &mut meta.fields {
            if locked.contains(&field.name) {
                field.readonly = true;
            }
            if let Some(rel) = &mut field.relation
                && rel.model.as_deref().is_some_and(|target| !viewable(target))
            {
                rel.model = None;
            }
        }
        meta.related.retain(|rel| viewable(&rel.model));
        meta.actions
            .retain(|action| access.can_run(&model.meta, &action.name));
        let editable = meta.fields.iter().any(|f| !f.readonly && !f.primary_key);
        meta.capabilities = Capabilities {
            update: caps.update && editable,
            ..caps
        };
        Some(Cow::Owned(meta))
    }

    /// The users' role settings, if the user may manage roles: roles are on
    /// and the user has full access.
    fn role_admin(&self, access: &Access) -> AdminResult<&UserRoles> {
        let roles = self.0.roles.as_ref().ok_or(AdminError::NotFound)?;
        if !access.is_full() {
            return Err(AdminError::Forbidden);
        }
        Ok(roles)
    }

    fn metas(&self) -> Vec<&ModelMeta> {
        self.0.models.iter().map(|m| &m.meta).collect()
    }
}

/// Refuse API requests that a page on another origin made, and writes that
/// lack [`CSRF_HEADER`], before any handler runs.
///
/// Browsers send `Sec-Fetch-Site` with every request; the admin's own pages
/// send `same-origin`, and `none` is a URL the user typed. Requests without it
/// (scripts, older browsers) pass, and still need the header to write.
fn check_origin(method: &Method, headers: &HeaderMap) -> AdminResult<()> {
    if let Some(site) = headers.get("sec-fetch-site")
        && !matches!(site.as_bytes(), b"same-origin" | b"none")
    {
        return Err(AdminError::bad_request(
            "requests from other sites are not accepted",
        ));
    }
    if !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
        && headers.get(CSRF_HEADER).and_then(|v| v.to_str().ok()) != Some(CSRF_VALUE)
    {
        return Err(AdminError::bad_request(format!(
            "missing `{CSRF_HEADER}: {CSRF_VALUE}` header"
        )));
    }
    Ok(())
}

async fn guard(request: Request, next: Next) -> Response {
    match check_origin(request.method(), request.headers()) {
        Ok(()) => next.run(request).await,
        Err(err) => err.into_response(),
    }
}

/// The authenticated admin user of a request and what they may do. Every
/// handler but `config` and `sign_out` takes it, so they refuse requests that
/// fail to authenticate.
pub(crate) struct Authed {
    pub user: AdminUser,
    pub access: Access,
}

impl FromRequestParts<AdminState> for Authed {
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, state: &AdminState) -> AdminResult<Self> {
        let user = state.0.auth.authenticate(&state.0.ctx, parts).await?;
        let access = match user.role {
            None => Access::Full,
            // Without `AdminAuth::roles` the admin does not know the role
            // column, so nothing would stop the user from changing their own
            // role.
            Some(_) if state.0.roles.is_none() => {
                return Err(AdminError::Internal(
                    "the user has a role, but `AdminAuth::roles` returns `None`".to_string(),
                ));
            }
            // A role that no longer exists grants nothing.
            Some(id) => Access::Role(
                roles::find(&state.0.ctx.db, id)
                    .await?
                    .ok_or(AdminError::Forbidden)?,
            ),
        };
        Ok(Self { user, access })
    }
}

/// The request's Loco session; `None` when session cookies cannot be trusted
/// (see [`session::available`]).
pub(crate) struct LocoSession(Option<Session>);

impl FromRequestParts<AdminState> for LocoSession {
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, state: &AdminState) -> AdminResult<Self> {
        session::load(&state.0.ctx, parts)
            .await
            .map(Self)
            .map_err(|e| AdminError::Internal(e.to_string()))
    }
}

fn rejection(err: &JsonRejection) -> AdminError {
    if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
        AdminError::PayloadTooLarge
    } else {
        AdminError::bad_request(err.body_text())
    }
}

/// The submitted fields of a record.
type Fields = BTreeMap<String, ClientJson>;

fn body(input: Result<Json<Fields>, JsonRejection>) -> AdminResult<Map<String, JsonValue>> {
    let Json(fields) = input.map_err(|e| rejection(&e))?;
    Ok(fields
        .into_iter()
        .map(|(name, ClientJson(value))| (name, value))
        .collect())
}

/// The records a bulk delete or custom action applies to.
#[derive(Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct KeysBody {
    keys: Vec<String>,
}

/// The selected record keys: at least one, and at most one full page, since
/// each key costs a query inside one transaction.
fn keys(input: Result<Json<KeysBody>, JsonRejection>) -> AdminResult<Vec<String>> {
    let Json(body) = input.map_err(|e| rejection(&e))?;
    if body.keys.is_empty() {
        return Err(AdminError::bad_request("no records selected"));
    }
    if body.keys.len() as u64 > MAX_PER_PAGE {
        return Err(AdminError::bad_request(format!(
            "at most {MAX_PER_PAGE} records can be selected at once"
        )));
    }
    Ok(body.keys)
}

pub(crate) fn router() -> Router<AdminState> {
    Router::new()
        .route("/config", get(config))
        .route("/me", get(me))
        .route("/schema", get(schema))
        .route("/stats", get(stats))
        .route("/models/{model}/records", get(list).post(create))
        .route("/models/{model}/count", get(count))
        .route(
            "/models/{model}/records/{key}",
            get(show).patch(update).put(update).delete(destroy),
        )
        .route("/models/{model}/bulk-delete", post(bulk_delete))
        .route("/models/{model}/actions/{action}", post(run_action))
        .route("/models/{model}/export", get(export))
        .route("/models/{model}/lookup", get(lookup))
        .route("/roles", get(list_roles).post(create_role))
        .route(
            "/roles/{id}",
            get(show_role)
                .patch(update_role)
                .put(update_role)
                .delete(delete_role),
        )
        .route("/session", post(sign_in).delete(sign_out))
        .fallback(|| async { AdminError::NotFound })
        .layer(from_fn(guard))
}

// Response bodies. `src/bindings.rs` generates their TypeScript types, and
// those of the request bodies, for the UI.

/// Title shown in the UI. It is fixed, like the `<title>` in `frontend/index.html`.
const TITLE: &str = "Muy Loco Admin";

/// What the UI needs before anyone signs in.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct AdminConfig {
    title: &'static str,
    /// The admin's mount path.
    base_path: String,
    /// Target of the "Visit site" link; `null` hides it.
    site_url: Option<String>,
    login: LoginMethod,
}

/// The signed-in user as the UI shows them.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct CurrentUser {
    id: String,
    name: String,
    /// The user's role; `null` for full access.
    role: Option<RoleRef>,
    /// Roles are on and the user has full access.
    can_manage_roles: bool,
}

impl CurrentUser {
    fn new(state: &AdminState, authed: &Authed) -> Self {
        let role = match &authed.access {
            Access::Full => None,
            Access::Role(role) => Some(RoleRef {
                id: role.id,
                name: role.name.clone(),
            }),
        };
        Self {
            id: authed.user.id.clone(),
            name: authed.user.name.clone(),
            role,
            can_manage_roles: state.0.roles.is_some() && authed.access.is_full(),
        }
    }
}

/// A role by id and name.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct RoleRef {
    id: i64,
    name: String,
}

/// The models the user may view.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct SchemaResponse<'a> {
    models: Vec<Cow<'a, ModelMeta>>,
}

/// Model name to its number of records, for the models the user may view.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct StatsResponse {
    counts: BTreeMap<String, Count>,
}

/// How many records match a list's search and filters.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct CountResponse {
    count: Count,
}

/// Foreign-key field name, then the key value as text, to the label of the
/// record it points at.
type Labels = BTreeMap<String, BTreeMap<String, String>>;

/// A page of records, with the labels of the records they point at.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct ListResponse {
    #[serde(flatten)]
    page: Page,
    labels: Labels,
}

/// A record, with the labels of the records it points at.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct RecordResponse {
    record: Record,
    labels: Labels,
}

/// How many records were deleted.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct DeleteResponse {
    deleted: u64,
}

/// What a custom action reported.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct ActionResponse {
    message: String,
}

/// Options for a foreign-key picker.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct LookupResponse {
    choices: Vec<Choice>,
}

/// A role and how many users have it.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct RoleWithUsers {
    #[serde(flatten)]
    role: Role,
    /// How many users have the role.
    users: u64,
}

impl RoleWithUsers {
    fn new(role: Role, users: &BTreeMap<i64, u64>) -> Self {
        let users = users.get(&role.id).copied().unwrap_or(0);
        Self { role, users }
    }
}

/// All roles.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct RolesResponse {
    roles: Vec<RoleWithUsers>,
}

/// One role.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub(crate) struct RoleResponse {
    role: RoleWithUsers,
}

async fn config(State(state): State<AdminState>) -> Json<AdminConfig> {
    Json(AdminConfig {
        title: TITLE,
        base_path: state.0.base_path.clone(),
        site_url: state.0.site_url.clone(),
        login: state.0.auth.login(),
    })
}

async fn me(State(state): State<AdminState>, authed: Authed) -> Json<CurrentUser> {
    Json(CurrentUser::new(&state, &authed))
}

/// Start a session for the user the request authenticates as: the login form
/// posts the token it got from the app here (as `Authorization: Bearer`) and
/// keeps only the session cookie. Only available with [`LoginMethod::Form`].
async fn sign_in(
    State(state): State<AdminState>,
    authed: AdminResult<Authed>,
    LocoSession(session): LocoSession,
) -> AdminResult<Response> {
    if !matches!(state.0.auth.login(), LoginMethod::Form(_)) {
        return Err(AdminError::NotFound);
    }
    let authed = authed?;
    // Mounting checked that sessions can be trusted.
    let session = session.ok_or_else(|| AdminError::Internal("sessions unavailable".into()))?;
    // A fresh session, so one planted before sign-in is worth nothing.
    let session = session.renew().set_user_id(authed.user.id.clone());
    Ok((session, Json(CurrentUser::new(&state, &authed))).into_response())
}

/// End the request's session. It is the app's session too, so this signs the
/// user out of both.
async fn sign_out(LocoSession(session): LocoSession) -> Response {
    match session {
        Some(session) => (session.clear(), StatusCode::NO_CONTENT).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

async fn schema(State(state): State<AdminState>, Authed { access, .. }: Authed) -> Response {
    let models = state
        .0
        .models
        .iter()
        .filter_map(|m| state.visible(m, &access))
        .collect();
    Json(SchemaResponse { models }).into_response()
}

/// How many records each model the user may view has, for the dashboard.
async fn stats(
    State(state): State<AdminState>,
    Authed { access, .. }: Authed,
) -> AdminResult<Json<StatsResponse>> {
    let mut counts = BTreeMap::new();
    for model in &state.0.models {
        if !access.can_view(&model.meta) {
            continue;
        }
        let count = model
            .resource
            .count(&state.0.ctx.db, &ListParams::default())
            .await?;
        counts.insert(model.meta.name.clone(), count);
    }
    Ok(Json(StatsResponse { counts }))
}

/// Labels of the records that foreign keys in `records` point at: role names
/// for the role column, and labels from the models the user may view.
async fn fk_labels(
    state: &AdminState,
    model: &Model,
    access: &Access,
    records: &[&Record],
) -> AdminResult<Labels> {
    let mut out = BTreeMap::new();
    for field in &model.meta.fields {
        let values = || {
            records
                .iter()
                .filter_map(|r| r.values.get(&field.name))
                .filter(|v| !v.is_null())
        };
        if field.role {
            let ids: Vec<i64> = values()
                .filter_map(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
                .collect();
            if ids.is_empty() {
                continue;
            }
            let names = roles::names(&state.0.ctx.db, ids).await?;
            out.insert(
                field.name.clone(),
                names
                    .into_iter()
                    .map(|(id, name)| (id.to_string(), name))
                    .collect(),
            );
            continue;
        }
        let Some(rel) = &field.relation else { continue };
        let Some(target_name) = rel.model.as_deref() else {
            continue;
        };
        let Some(target) = state.model(target_name) else {
            continue;
        };
        if !access.can_view(&target.meta) {
            continue;
        }
        let values: Vec<JsonValue> = values().cloned().collect();
        if values.is_empty() {
            continue;
        }
        let labels = target
            .resource
            .labels(&state.0.ctx.db, &rel.column, &values)
            .await?;
        out.insert(field.name.clone(), labels);
    }
    Ok(out)
}

async fn list(
    State(state): State<AdminState>,
    Authed { access, .. }: Authed,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> AdminResult<Json<ListResponse>> {
    let model = state.authorize(&access, &name, Operation::View)?;
    let params = ListParams::from_query(&query)?;
    let page = model.resource.list(&state.0.ctx.db, &params).await?;
    let records: Vec<&Record> = page.records.iter().collect();
    let labels = fk_labels(&state, model, &access, &records).await?;
    Ok(Json(ListResponse { page, labels }))
}

/// How many records match a list's search and filters. Lists fetch this
/// apart from their pages, so paging does not count the records again.
async fn count(
    State(state): State<AdminState>,
    Authed { access, .. }: Authed,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> AdminResult<Json<CountResponse>> {
    let model = state.authorize(&access, &name, Operation::View)?;
    let params = ListParams::from_query(&query)?;
    let count = model.resource.count(&state.0.ctx.db, &params).await?;
    Ok(Json(CountResponse { count }))
}

async fn record_response(
    state: &AdminState,
    model: &Model,
    access: &Access,
    record: Record,
) -> AdminResult<Json<RecordResponse>> {
    let labels = fk_labels(state, model, access, &[&record]).await?;
    Ok(Json(RecordResponse { record, labels }))
}

async fn show(
    State(state): State<AdminState>,
    Authed { access, .. }: Authed,
    Path((name, key)): Path<(String, String)>,
) -> AdminResult<Json<RecordResponse>> {
    let model = state.authorize(&access, &name, Operation::View)?;
    let record = model.resource.get(&state.0.ctx.db, &key).await?;
    record_response(&state, model, &access, record).await
}

async fn create(
    State(state): State<AdminState>,
    Authed { access, .. }: Authed,
    Path(name): Path<String>,
    input: Result<Json<Fields>, JsonRejection>,
) -> AdminResult<Response> {
    let model = state.authorize(&access, &name, Operation::Create)?;
    let input = body(input)?;
    let locked = state.locked(model, &access);
    let record = model
        .resource
        .create(&state.0.ctx.db, input, &locked)
        .await?;
    let json = record_response(&state, model, &access, record).await?;
    Ok((StatusCode::CREATED, json).into_response())
}

async fn update(
    State(state): State<AdminState>,
    Authed { access, .. }: Authed,
    Path((name, key)): Path<(String, String)>,
    input: Result<Json<Fields>, JsonRejection>,
) -> AdminResult<Json<RecordResponse>> {
    let model = state.authorize(&access, &name, Operation::Update)?;
    let input = body(input)?;
    let locked = state.locked(model, &access);
    let record = model
        .resource
        .update(&state.0.ctx.db, &key, input, &locked)
        .await?;
    record_response(&state, model, &access, record).await
}

async fn destroy(
    State(state): State<AdminState>,
    Authed { access, .. }: Authed,
    Path((name, key)): Path<(String, String)>,
) -> AdminResult<Json<DeleteResponse>> {
    let model = state.authorize(&access, &name, Operation::Delete)?;
    let deleted = model.resource.delete(&state.0.ctx.db, &[key]).await?;
    Ok(Json(DeleteResponse { deleted }))
}

async fn bulk_delete(
    State(state): State<AdminState>,
    Authed { access, .. }: Authed,
    Path(name): Path<String>,
    input: Result<Json<KeysBody>, JsonRejection>,
) -> AdminResult<Json<DeleteResponse>> {
    let model = state.authorize(&access, &name, Operation::Delete)?;
    let deleted = model
        .resource
        .delete(&state.0.ctx.db, &keys(input)?)
        .await?;
    Ok(Json(DeleteResponse { deleted }))
}

async fn run_action(
    State(state): State<AdminState>,
    Authed { access, .. }: Authed,
    Path((name, action)): Path<(String, String)>,
    input: Result<Json<KeysBody>, JsonRejection>,
) -> AdminResult<Json<ActionResponse>> {
    let model = state.authorize(&access, &name, Operation::Action(&action))?;
    let message = model
        .resource
        .run_action(&state.0.ctx, &action, &keys(input)?)
        .await?;
    Ok(Json(ActionResponse { message }))
}

async fn export(
    State(state): State<AdminState>,
    Authed { access, .. }: Authed,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> AdminResult<Response> {
    let model = state.authorize(&access, &name, Operation::Export)?;
    let params = ListParams::from_query(&query)?;
    let idle = state.0.export_idle_timeout;
    let limit = state.0.export_timeout;
    // The limit is on the whole export, from waiting for a database
    // connection on. One too long to add to the clock is no limit.
    let deadline = Instant::now().checked_add(limit);
    let starting =
        Arc::clone(&model.resource).export(&state.0.ctx.db, &params, idle.saturating_mul(2));
    let csv = match deadline {
        Some(deadline) => timeout_at(deadline, starting).await.map_err(|_| {
            AdminError::Internal(format!("CSV export did not start within {limit:?}"))
        })??,
        None => starting.await?,
    };
    let filename = format!(
        "attachment; filename=\"{}.csv\"",
        model.meta.name.replace('"', "")
    );
    let disposition = HeaderValue::from_str(&filename)
        .unwrap_or_else(|_| HeaderValue::from_static("attachment; filename=\"export.csv\""));
    Ok((
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/csv; charset=utf-8"),
            ),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        spawn_export(csv, idle, deadline),
    )
        .into_response())
}

/// Why an export's task stopped waiting.
enum Stopped {
    /// Nothing happened for the idle timeout.
    Idle,
    /// The export ran out of time.
    Late,
}

/// `future`'s output, unless it takes longer than `idle` or is still running
/// at `deadline`.
async fn within<F: Future>(
    idle: Duration,
    deadline: Option<Instant>,
    future: F,
) -> Result<F::Output, Stopped> {
    let Some(deadline) = deadline else {
        return timeout(idle, future).await.map_err(|_| Stopped::Idle);
    };
    let left = deadline.saturating_duration_since(Instant::now());
    // `timeout` polls the future before its timer, so on its own it would
    // let work that is ready through after the deadline.
    if left.is_zero() {
        return Err(Stopped::Late);
    }
    match timeout(idle.min(left), future).await {
        // A step can also run past the deadline in the poll that finishes it.
        Ok(_) if Instant::now() >= deadline => Err(Stopped::Late),
        Ok(output) => Ok(output),
        Err(_) if left <= idle => Err(Stopped::Late),
        Err(_) => Err(Stopped::Idle),
    }
}

/// Run `csv` in its own task and hand chunks to the response one at a time.
///
/// A stalled download stops the server from reading the response body, so a
/// timeout inside the body would never fire. Here the task waits at most
/// `idle` for the database to produce a chunk and for the client to take it,
/// and until `deadline` in all, so a client that reads just fast enough cannot
/// keep the export's connection either; otherwise it stops, which rolls the
/// export's transaction back and frees its connection. A response that ends
/// early is aborted with an error, so the client never mistakes it for a
/// complete file.
fn spawn_export(mut csv: CsvStream, idle: Duration, deadline: Option<Instant>) -> Body {
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(1);
    let finished = Arc::new(AtomicBool::new(false));
    let done = Arc::clone(&finished);
    tokio::spawn(async move {
        let late = || tracing::warn!("CSV export stopped: it took longer than the export timeout");
        loop {
            let chunk = match within(idle, deadline, csv.next()).await {
                Ok(Some(Ok(chunk))) => chunk,
                Ok(None) => return done.store(true, Ordering::Release),
                Ok(Some(Err(err))) => return tracing::error!(error = %err, "CSV export failed"),
                Err(Stopped::Idle) => {
                    return tracing::warn!("CSV export stopped: no rows from the database");
                }
                Err(Stopped::Late) => return late(),
            };
            match within(idle, deadline, tx.send(chunk)).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return,
                Err(Stopped::Idle) => {
                    return tracing::warn!("CSV export stopped: the client stopped reading");
                }
                Err(Stopped::Late) => return late(),
            }
        }
    });
    Body::from_stream(
        stream::unfold(Some((rx, finished)), |state| async move {
            let (mut rx, finished) = state?;
            match rx.recv().await {
                Some(chunk) => Some((Ok(chunk), Some((rx, finished)))),
                None if finished.load(Ordering::Acquire) => None,
                None => Some((
                    Err(AdminError::Internal(
                        "CSV export did not finish".to_string(),
                    )),
                    None,
                )),
            }
        })
        // Middleware such as compression may poll the body again after its end.
        .fuse(),
    )
}

#[derive(Deserialize)]
pub(crate) struct LookupQuery {
    q: Option<String>,
    column: Option<String>,
    limit: Option<u64>,
}

async fn lookup(
    State(state): State<AdminState>,
    Authed { access, .. }: Authed,
    Path(name): Path<String>,
    Query(query): Query<LookupQuery>,
) -> AdminResult<Json<LookupResponse>> {
    let model = state.authorize(&access, &name, Operation::View)?;
    let limit = query
        .limit
        .unwrap_or(LOOKUP_LIMIT)
        .clamp(1, MAX_LOOKUP_LIMIT);
    let choices = model
        .resource
        .lookup(
            &state.0.ctx.db,
            query.q.as_deref(),
            query.column.as_deref(),
            limit,
        )
        .await?;
    Ok(Json(LookupResponse { choices }))
}

/// A role id from the URL; anything else names no role.
fn role_id(id: &str) -> AdminResult<i64> {
    id.parse().map_err(|_| AdminError::NotFound)
}

fn role_input(input: Result<Json<RoleInput>, JsonRejection>) -> AdminResult<RoleInput> {
    input.map(|Json(input)| input).map_err(|e| rejection(&e))
}

async fn list_roles(
    State(state): State<AdminState>,
    Authed { access, .. }: Authed,
) -> AdminResult<Json<RolesResponse>> {
    let users = state.role_admin(&access)?;
    let db = &state.0.ctx.db;
    let counts = roles::assigned(db, users, None).await?;
    let roles = roles::all(db)
        .await?
        .into_iter()
        .map(|role| RoleWithUsers::new(role, &counts))
        .collect();
    Ok(Json(RolesResponse { roles }))
}

async fn show_role(
    State(state): State<AdminState>,
    Authed { access, .. }: Authed,
    Path(id): Path<String>,
) -> AdminResult<Json<RoleResponse>> {
    let users = state.role_admin(&access)?;
    let id = role_id(&id)?;
    let db = &state.0.ctx.db;
    let role = roles::find(db, id).await?.ok_or(AdminError::NotFound)?;
    let counts = roles::assigned(db, users, Some(id)).await?;
    Ok(Json(RoleResponse {
        role: RoleWithUsers::new(role, &counts),
    }))
}

async fn create_role(
    State(state): State<AdminState>,
    Authed { access, .. }: Authed,
    input: Result<Json<RoleInput>, JsonRejection>,
) -> AdminResult<Response> {
    state.role_admin(&access)?;
    let role = roles::create(&state.0.ctx.db, &state.metas(), role_input(input)?).await?;
    let role = RoleWithUsers { role, users: 0 };
    Ok((StatusCode::CREATED, Json(RoleResponse { role })).into_response())
}

async fn update_role(
    State(state): State<AdminState>,
    Authed { access, .. }: Authed,
    Path(id): Path<String>,
    input: Result<Json<RoleInput>, JsonRejection>,
) -> AdminResult<Json<RoleResponse>> {
    let users = state.role_admin(&access)?;
    let id = role_id(&id)?;
    let db = &state.0.ctx.db;
    let role = roles::update(db, &state.metas(), id, role_input(input)?).await?;
    let counts = roles::assigned(db, users, Some(id)).await?;
    Ok(Json(RoleResponse {
        role: RoleWithUsers::new(role, &counts),
    }))
}

async fn delete_role(
    State(state): State<AdminState>,
    Authed { access, .. }: Authed,
    Path(id): Path<String>,
) -> AdminResult<Json<DeleteResponse>> {
    let users = state.role_admin(&access)?;
    roles::delete(&state.0.ctx.db, users, role_id(&id)?).await?;
    Ok(Json(DeleteResponse { deleted: 1 }))
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};

    use super::*;

    #[tokio::test]
    async fn export_steps_stop_when_idle_or_past_the_deadline() {
        let idle = Duration::from_millis(20);
        let ahead = Instant::now().checked_add(Duration::from_mins(1));
        assert!(matches!(within(idle, None, ready(1)).await, Ok(1)));
        assert!(matches!(within(idle, ahead, ready(1)).await, Ok(1)));
        assert!(matches!(
            within(idle, None, pending::<()>()).await,
            Err(Stopped::Idle)
        ));
        assert!(matches!(
            within(idle, ahead, pending::<()>()).await,
            Err(Stopped::Idle)
        ));

        let soon = Instant::now().checked_add(idle);
        let patient = Duration::from_mins(1);
        assert!(matches!(
            within(patient, soon, pending::<()>()).await,
            Err(Stopped::Late)
        ));
        // Past the deadline, even a step that is ready is refused.
        assert!(matches!(
            within(patient, soon, ready(1)).await,
            Err(Stopped::Late)
        ));
        // So is one that only finishes after it.
        let soon = Instant::now().checked_add(idle);
        let slow = async {
            std::thread::sleep(idle * 2);
            1
        };
        assert!(matches!(
            within(patient, soon, slow).await,
            Err(Stopped::Late)
        ));
    }
}
