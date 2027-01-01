//! Local, read-only service requests. The page supplies the route and its
//! broker determines the visitor. No arbitrary Action enters this interface.
use super::message::{Fields, Request};
use super::{hex, msg, Replay, Result};
use psibase::{
    account,
    files_format::{stored_chunk, Cid},
    AccountNumber, Action, DbId, HttpHeader, HttpReply, HttpRequest, MethodNumber,
    SignedTransaction,
};
use psinode_native::{
    block_context::BlockContext, db_mode::DbMode, transaction_context::TransactionContext,
};
use psio::graphql::{self, service::Published};
use serde_json::{json, Value};
use std::rc::Rc;

// The pinned node's rows.rs as it is: `plan` and `RowsBody::read_part` are
// used here, the parts for ranges and for a connection are not.
#[allow(dead_code)]
#[path = "native_rows.rs"]
mod native_rows;

const MAX_GRAPHQL: usize = 64 << 10;
/// The longest body put together from rows. It is built in this module's
/// memory, and a query service must not be able to exhaust that.
const MAX_ROWS_BODY: u64 = 256 << 20;
const HTTP: AccountNumber = account!("http");
const XHTTP: AccountNumber = account!("x-http");

fn read(
    bc: &Rc<BlockContext>,
    sender: AccountNumber,
    service: AccountNumber,
    method: &str,
    args: Vec<u8>,
) -> Result<Vec<u8>> {
    let mut mode = DbMode::rpc();
    mode.sockets = false;
    let tc = TransactionContext::new(bc, Rc::new(SignedTransaction::default()), mode);
    tc.browser_read(Action {
        sender,
        service,
        method: MethodNumber::from_name(method),
        rawData: args,
    })
    .map_err(msg)
}

// A stored file of more than one chunk. The query service answers with the
// rows that hold it and the node sends their values as the body. The plan
// is the node's own. No `Range` reaches this path, so the answer is the
// whole file, or 304 for a tag the page already holds.
//
// A chunk this browser does not hold yet is named in the error, as for a
// read inside a service: the page fetches it, checks it against its ID and
// asks again. The rows are looked up before any is copied, so each such
// round costs no more than the lookup.
fn send_rows(
    bc: &Rc<BlockContext>,
    method: &str,
    if_none_match: Option<&str>,
    reply: &mut HttpReply,
) -> Result<()> {
    let mut headers = Fields::default();
    if let Some(tag) = if_none_match {
        headers.set("If-None-Match", tag.as_bytes());
    }
    let request = Request {
        method: method.into(),
        headers,
    };
    match native_rows::plan(&request, reply)? {
        None => {}
        Some(native_rows::Plan::Bare { status, .. }) => reply.status = status,
        Some(native_rows::Plan::Rows {
            status,
            length,
            parts,
            ..
        }) => {
            if length > MAX_ROWS_BODY {
                return Err(format!(
                    "A file of {length} bytes is longer than this node reads whole ({MAX_ROWS_BODY})"
                ));
            }
            for part in &parts {
                if part.db == DbId::WriteOnly && !bc.db.kv_contains(part.db, &part.key).map_err(msg)? {
                    if let Some(hash) =
                        stored_chunk::hash_of_data_key(account!("ipfs").value, &part.key)
                    {
                        return Err(format!("Missing verified chunk {}", Cid::raw(hash)));
                    }
                }
            }
            let body = native_rows::RowsBody {
                length,
                parts,
                db: None,
            };
            let read = |db: DbId, key: &[u8]| bc.db.kv_get_raw(db, key).map_err(msg);
            let mut bytes = Vec::with_capacity(length as usize);
            for index in 0..body.parts.len() {
                bytes.extend(body.read_part(index, &read)?);
            }
            reply.status = status;
            reply.body = bytes;
        }
    }
    Ok(())
}

// These read-only Common API routes are shared across all app origins.
// The account-exists endpoint receives just the name supplied in its URL.
pub(super) fn common(bc: &Rc<BlockContext>, path: &str) -> Result<HttpReply> {
    let request = HttpRequest {
        host: "common-api.localhost".into(),
        method: "GET".into(),
        target: path.into(),
        contentType: String::new(),
        headers: Vec::new(),
        body: Vec::new(),
    };
    let bytes = read(
        bc,
        HTTP,
        account!("common-api"),
        "serveSys",
        psio::to_pssz(&(request,)),
    )?;
    psio::from_pssz::<Option<HttpReply>>(&bytes)
        .map_err(msg)?
        .ok_or("No Common API response".into())
}

fn name(s: &str) -> Result<AccountNumber> {
    let account = AccountNumber::from_exact(s).map_err(msg)?;
    if account == AccountNumber::default()
        || account.is_subaccount()
        || s.starts_with("x-")
        || !s
            .as_bytes()
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err("Invalid local query account".into());
    }
    Ok(account)
}

// Read-only data routes. Only the platform's fixed query endpoints accept
// POST. All other guest endpoints must be paths on the registered account,
// never a node command or a second proxy. Keep canonical URL-encoded names
// but reject encoded separators, dot segments and ambiguous double decodes.
fn data_path(target: &str) -> bool {
    let path = target.split_once('?').map_or(target, |x| x.0);
    if !path.starts_with('/')
        || path.contains("//")
        || target
            .bytes()
            .any(|b| !(33..=126).contains(&b) || matches!(b, b'#' | b'\\'))
    {
        return false;
    }
    let mut parts = path[1..].split('/');
    let prefix = parts.next().unwrap_or("");
    if prefix.is_empty()
        || matches!(
            prefix,
            "common"
                | "native"
                | "_node"
                | "proxy"
                | "login"
                | "push_transaction"
                | "sandbox"
                | ".well-known"
                | "events"
                | "sync"
        )
    {
        return false;
    }
    for segment in std::iter::once(prefix).chain(parts) {
        if matches!(segment, "." | "..") {
            return false;
        }
        let mut raw = segment.as_bytes().iter().copied();
        while let Some(byte) = raw.next() {
            if byte != b'%' {
                continue;
            }
            let Some(hi) = raw.next().and_then(|b| (b as char).to_digit(16)) else {
                return false;
            };
            let Some(lo) = raw.next().and_then(|b| (b as char).to_digit(16)) else {
                return false;
            };
            // The standard URL parser need never escape an ASCII letter,
            // digit or underscore in these names. In particular no encoded
            // spelling of a reserved route should reach guest code.
            if !matches!(
                (hi << 4) | lo,
                32 | 34 | 35 | 39 | 60 | 62 | 96 | 123 | 125 | 128..=255
            ) {
                return false;
            }
        }
    }
    true
}

// Mirror HttpServerRequest.hpp for proxied bytes. Never apply a guest's
// cookies, location, cross-origin policy, or active content on another
// application's origin. Only a browser image request can consume an SVG
// there. The broker obtains that bit from Request.destination.
fn safe_data(reply: &mut HttpReply, proxied: bool, picture: bool) -> Result<Value> {
    if !(200..=599).contains(&reply.status)
        || reply.contentType.bytes().any(|b| !(32..=126).contains(&b))
    {
        return Err("Invalid local reply".into());
    }
    let mime = reply
        .contentType
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let mime = mime.as_str();
    let accepted = matches!(
        mime,
        "application/json"
            | "application/octet-stream"
            | "application/zip"
            | "image/avif"
            | "image/gif"
            | "image/jpeg"
            | "image/png"
            | "image/webp"
            | "image/x-icon"
            | "text/plain"
    ) || (mime == "image/svg+xml" && (!proxied || picture))
        || (!proxied && mime == "application/wasm");
    let mut headers = json!({});
    for name in [
        "ETag",
        "Cache-Control",
        "Content-Security-Policy",
        "X-Content-Type-Options",
    ] {
        if let Some(header) = reply.headers.iter().find(|h| h.matches(name)) {
            let value = header.value.to_str().map_err(msg)?;
            if value.bytes().any(|b| !(32..=126).contains(&b)) {
                return Err("Invalid local response header".into());
            }
            headers[name] = json!(value);
        }
    }
    // The local broker is a data endpoint. Executable pages and scripts
    // must go through the verified static-site path and its own CSP.
    if (300..400).contains(&reply.status) && reply.status != 304
        || reply
            .headers
            .iter()
            .any(|h| h.matches("X-Psibase-Send-Rows") || h.matches("Content-Encoding"))
    {
        *reply = refusal(502);
        headers = json!({});
    } else if !accepted && !reply.body.is_empty() {
        if reply.status >= 400 {
            reply.contentType = "text/plain".into()
        } else {
            *reply = refusal(403);
            headers = json!({});
        }
    } else if matches!(mime, "application/zip" | "application/octet-stream") && proxied {
        headers["Content-Disposition"] = json!("attachment");
    } else if mime == "image/svg+xml" && proxied {
        headers["Vary"] = json!("Sec-Fetch-Dest");
    }
    headers["X-Content-Type-Options"] = json!("nosniff");
    if proxied
        || !headers["Content-Security-Policy"]
            .as_str()
            .is_some_and(|csp| csp.starts_with("sandbox; default-src 'none'"))
    {
        headers["Content-Security-Policy"] = json!("sandbox; default-src 'none'");
    }
    Ok(headers)
}

fn refusal(status: u16) -> HttpReply {
    HttpReply {
        status,
        contentType: "application/json".into(),
        body: br#"{"error":"Only data responses are supported here"}"#.to_vec(),
        headers: vec![],
    }
}

pub(super) fn serve(
    r: &Replay,
    fork: Option<&super::sandbox::Fork>,
    cache: Option<&psinode_native::db::ConstRevisionPtr>,
    input: &[u8],
) -> Result<Vec<u8>> {
    if input.len() < 4 || input.len() > (4 << 20) {
        return Err("Invalid query envelope".into());
    }
    let n = u32::from_le_bytes(input[..4].try_into().unwrap()) as usize;
    if n > 4096 || n > input.len() - 4 {
        return Err("Invalid query metadata".into());
    }
    let spec: Value = serde_json::from_slice(&input[4..4 + n]).map_err(msg)?;
    let raw = spec["account"]
        .as_str()
        .ok_or("Missing local query account")?;
    let account = name(raw)?;
    let user = match &spec["user"] {
        Value::Null => None,
        Value::String(s) => Some(name(s)?),
        _ => return Err("Invalid visitor".into()),
    };
    let target = spec["target"].as_str().ok_or("Missing query target")?;
    let target = if target.starts_with("/pql-schema?") {
        "/pql-schema"
    } else {
        target
    };
    let method = spec["method"].as_str().ok_or("Missing request method")?;
    let shared = method == "GET"
        && (matches!(
            target,
            "/common/checkers" | "/common/tapos/head" | "/common/chainid"
        ) || target.starts_with("/common/account-exists?name="));
    let via = match &spec["via"] {
        Value::Null => None,
        Value::String(v) => {
            name(v)?;
            Some(v.as_str())
        }
        _ => return Err("Invalid proxy account".into()),
    };
    let get = method == "GET";
    let mut headers = Vec::new();
    if let Some(origin) = via {
        if shared {
            return Err("Unsupported proxy route".into());
        }
        headers.push(HttpHeader::new("X-Psibase-Via", origin));
    }
    if get {
        if let Some(tag) = spec["ifNoneMatch"].as_str() {
            if tag.bytes().any(|b| !(32..=126).contains(&b)) {
                return Err("Invalid If-None-Match header".into());
            }
            headers.push(HttpHeader::new("If-None-Match", tag));
        }
    }
    if !(shared
        || (get && data_path(target))
        || (method == "POST" && matches!(target, "/pql" | "/graphql")))
    {
        return Err("Unsupported local query route".into());
    }
    let body = &input[4 + n..];
    if method == "GET" && !body.is_empty() {
        return Err("Unexpected query body".into());
    }
    let (head, height, id) = if let Some(f) = fork {
        (f.head.clone(), f.signing.headNum, &f.signing.refBlockId)
    } else {
        (
            cache
                .cloned()
                .unwrap_or_else(|| r.system.shared_database.get_head()),
            r.height,
            r.prev.block_id(),
        )
    };
    let bc = BlockContext::new(&r.system, head, r.writer.clone(), true).map_err(msg)?;
    bc.start(None, AccountNumber::default(), 0, 0)
        .map_err(msg)?;
    let mut compiled = false;
    let mut reply = if shared {
        if let Some(fork) = fork.filter(|_| target == "/common/tapos/head") {
            // The most recent finalized reference may precede this fork.
            // Sandbox signatures must name the private block itself.
            HttpReply {
                status: 200,
                contentType: "application/octet-stream".into(),
                headers: vec![],
                body: psio::to_pssz(&fork.signing),
            }
        } else {
            common(&bc, target)?
        }
    } else {
        let result = read(&bc, XHTTP, HTTP, "getServer", psio::to_pssz(&(account,)))?;
        let server = psio::from_pssz::<Option<AccountNumber>>(&result).map_err(msg)?;
        let fetch = |path: &str, bytes: Vec<u8>| -> Result<Option<HttpReply>> {
            let Some(server) = server else {
                return Ok(None);
            };
            if server.to_string().starts_with("x-") {
                return Err("Invalid query service".into());
            }
            let request = HttpRequest {
                host: format!("{raw}.localhost"),
                method: if path == "/pql-schema" || get {
                    "GET"
                } else {
                    "POST"
                }
                .into(),
                target: path.into(),
                contentType: match path {
                    _ if get => "",
                    "/pql-schema" => "",
                    "/pql" => "application/octet-stream",
                    _ => spec["contentType"]
                        .as_str()
                        .unwrap_or("application/graphql"),
                }
                .to_string(),
                headers: headers.clone(),
                body: bytes,
            };
            let visitor = if via.is_some() { None } else { user };
            let ret = read(
                &bc,
                HTTP,
                server,
                "serveSys",
                psio::to_pssz(&(request, None::<i32>, visitor)),
            )?;
            psio::from_pssz::<Option<HttpReply>>(&ret).map_err(msg)
        };
        // Some services also use this URL with their own media types.
        // Those requests must reach serveSys unchanged.
        let media = spec["contentType"]
            .as_str()
            .unwrap_or("application/graphql")
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if method == "POST"
            && target == "/graphql"
            && matches!(
                media.as_str(),
                "" | "application/graphql" | "application/json"
            )
        {
            // Text clients use the same schema published by this revision and
            // run the resulting PQL in the very same guest as binary clients.
            match fetch("/pql-schema", vec![])? {
                Some(schema)
                    if schema.status == 200 && schema.contentType == "application/octet-stream" =>
                {
                    let answer = compile(&schema.body, body, |bytes| {
                        compiled = true;
                        let res = fetch("/pql", bytes)?.ok_or("No local PQL response")?;
                        if res.status != 200 {
                            return Err(format!("PQL request failed ({})", res.status));
                        }
                        Ok(res.body)
                    });
                    if let Err(message) = &answer {
                        if message.starts_with("Missing verified chunk ") {
                            return Err(message.clone());
                        }
                    }
                    // A service can publish PQL for part of its schema while
                    // serving the rest through its text handler. Only retry
                    // before dispatch. Never retry a refused or failed PQL
                    // execution, or exceed the text compilation limit.
                    let fallback = if !compiled && body.len() <= MAX_GRAPHQL {
                        fetch(target, body.to_vec())?
                    } else {
                        None
                    };
                    fallback.unwrap_or_else(|| {
                        let json = answer.unwrap_or_else(|message| {
                            json!({"errors":[{"message":message}]}).to_string()
                        });
                        HttpReply {
                            status: 200,
                            contentType: "application/json".into(),
                            headers: Vec::new(),
                            body: json.into_bytes(),
                        }
                    })
                }
                _ => fetch(target, body.to_vec())?.unwrap_or_else(not_found),
            }
        } else {
            fetch(target, body.to_vec())?.unwrap_or_else(not_found)
        }
    };
    if !shared {
        send_rows(&bc, method, spec["ifNoneMatch"].as_str().filter(|_| get), &mut reply)?;
    }
    let headers = safe_data(
        &mut reply,
        via.is_some(),
        spec["picture"].as_bool() == Some(true),
    )?;
    let mut metadata = json!({"status":reply.status,"contentType":reply.contentType,
        "compiled":compiled,"height":height,"id":hex(id), "sandbox":fork.is_some()});
    metadata["headers"] = headers;
    let metadata = serde_json::to_vec(&metadata).map_err(msg)?;
    let mut result = Vec::with_capacity(4 + metadata.len() + reply.body.len());
    result.extend((metadata.len() as u32).to_le_bytes());
    result.extend(metadata);
    result.extend(reply.body);
    Ok(result)
}

// Compile against this query service's current published PSSZ schema, not
// a hard-coded list of accounts or a manually reproduced response shape.
fn compile(
    schema: &[u8],
    body: &[u8],
    run: impl FnOnce(Vec<u8>) -> Result<Vec<u8>>,
) -> Result<String> {
    if body.len() > MAX_GRAPHQL {
        return Err("GraphQL request exceeds 64 KiB".into());
    }
    let schema = Published::from_bytes(schema).map_err(msg)?.schema;
    let mut text = std::str::from_utf8(body).map_err(msg)?;
    let mut operation = None;
    let mut variables = graphql::Variables::default();
    let args = serde_json::from_str::<Value>(text).ok();
    if let Some(obj) = &args {
        text = obj["query"].as_str().ok_or("Missing query")?;
        operation = obj["operationName"].as_str();
        if !obj["variables"].is_null() {
            variables = graphql::variables_from_json(&obj["variables"].to_string())?;
        }
    }
    let handlers = psibase::schema_handlers();
    let q = graphql::Query::new(&schema, text, operation, &variables, Some(&handlers))
        .map_err(|e| e.message)?;
    let reply = run(graphql::service::request(&q).map_err(msg)?)?;
    q.response_json(&schema, Some(&handlers), &reply)
        .map_err(msg)
}

fn not_found() -> HttpReply {
    HttpReply {
        status: 404,
        contentType: "text/plain".into(),
        headers: Vec::new(),
        body: b"Not found".to_vec(),
    }
}

// Use the native snapshot loader's exact Bytes ↔ Files-row check. Only a
// locally materialized write-only leaf is added, never an objective row.
pub(super) fn mount_chunk(
    r: &Replay,
    head: Option<&psinode_native::db::ConstRevisionPtr>,
    bytes: &[u8],
) -> Result<(psinode_native::db::ConstRevisionPtr, Vec<u8>)> {
    use psibase::files_format::{stored_chunk, Cid, CHUNK};
    use psinode_native::fork_db::{check_named_write_only_row, replicated_bytes_db};
    if bytes.len() > CHUNK {
        return Err("Oversize Files leaf".into());
    }
    let hash = psibase::sha256(bytes);
    let key = stored_chunk::data_key(account!("ipfs").value, &hash);
    let base = head
        .cloned()
        .unwrap_or_else(|| r.system.shared_database.get_head());
    let db = psinode_native::db::Database::new(r.system.shared_database.clone(), base);
    let _session = db.start_write(r.writer.clone()).map_err(msg)?;
    check_named_write_only_row(&db, &key, bytes).map_err(msg)?;
    db.kv_put_raw(replicated_bytes_db(), &key, bytes)
        .map_err(msg)?;
    let cached = db.get_modified_revision().map_err(msg)?;
    let reply = serde_json::to_vec(&json!({"cid":Cid::raw(hash.0).to_string(),"bytes":bytes.len()}))
        .map_err(msg)?;
    Ok((cached, reply))
}
