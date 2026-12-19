//! Minimal SQLite access through Windows' built-in winsqlite3.dll (loaded at runtime, no import lib).

use std::ffi::{c_void, CStr, CString};
use std::os::raw::{c_char, c_int};
use std::sync::OnceLock;

use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

type Sqlite3 = c_void;
type Stmt = c_void;

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;
const SQLITE_OPEN_URI: c_int = 0x0000_0040;
const SQLITE_OPEN_FULLMUTEX: c_int = 0x0001_0000;
// SQLITE_TRANSIENT = (sqlite3_destructor_type)-1
const SQLITE_TRANSIENT: isize = -1;

#[derive(Clone, Copy)]
struct Api {
    open_v2: unsafe extern "system" fn(*const c_char, *mut *mut Sqlite3, c_int, *const c_char) -> c_int,
    close: unsafe extern "system" fn(*mut Sqlite3) -> c_int,
    busy_timeout: unsafe extern "system" fn(*mut Sqlite3, c_int) -> c_int,
    prepare_v2: unsafe extern "system" fn(*mut Sqlite3, *const c_char, c_int, *mut *mut Stmt, *mut *const c_char) -> c_int,
    step: unsafe extern "system" fn(*mut Stmt) -> c_int,
    finalize: unsafe extern "system" fn(*mut Stmt) -> c_int,
    column_count: unsafe extern "system" fn(*mut Stmt) -> c_int,
    column_type: unsafe extern "system" fn(*mut Stmt, c_int) -> c_int,
    column_text: unsafe extern "system" fn(*mut Stmt, c_int) -> *const u8,
    column_bytes: unsafe extern "system" fn(*mut Stmt, c_int) -> c_int,
    column_int64: unsafe extern "system" fn(*mut Stmt, c_int) -> i64,
    bind_text: unsafe extern "system" fn(*mut Stmt, c_int, *const c_char, c_int, isize) -> c_int,
    errmsg: unsafe extern "system" fn(*mut Sqlite3) -> *const c_char,
    changes: unsafe extern "system" fn(*mut Sqlite3) -> c_int,
    exec: unsafe extern "system" fn(*mut Sqlite3, *const c_char, *const c_void, *mut c_void, *mut *mut c_char) -> c_int,
    free: unsafe extern "system" fn(*mut c_void),
}

unsafe fn sym<T: Copy>(module: isize, name: &[u8]) -> Option<T> {
    let proc = GetProcAddress(module as _, name.as_ptr() as *const u8);
    let f = proc?;
    Some(std::mem::transmute_copy(&f))
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let name: Vec<u16> = "winsqlite3.dll".encode_utf16().chain(std::iter::once(0)).collect();
        let module = LoadLibraryW(name.as_ptr());
        if module == 0 {
            return None;
        }
        Some(Api {
            open_v2: sym(module, b"sqlite3_open_v2\0")?,
            close: sym(module, b"sqlite3_close\0")?,
            busy_timeout: sym(module, b"sqlite3_busy_timeout\0")?,
            prepare_v2: sym(module, b"sqlite3_prepare_v2\0")?,
            step: sym(module, b"sqlite3_step\0")?,
            finalize: sym(module, b"sqlite3_finalize\0")?,
            column_count: sym(module, b"sqlite3_column_count\0")?,
            column_type: sym(module, b"sqlite3_column_type\0")?,
            column_text: sym(module, b"sqlite3_column_text\0")?,
            column_bytes: sym(module, b"sqlite3_column_bytes\0")?,
            column_int64: sym(module, b"sqlite3_column_int64\0")?,
            bind_text: sym(module, b"sqlite3_bind_text\0")?,
            errmsg: sym(module, b"sqlite3_errmsg\0")?,
            changes: sym(module, b"sqlite3_changes\0")?,
            exec: sym(module, b"sqlite3_exec\0")?,
            free: sym(module, b"sqlite3_free\0")?,
        })
    })
    .as_ref()
}

pub type Row = Vec<Option<String>>;

fn last_err(api: &Api, db: *mut Sqlite3) -> String {
    unsafe {
        let p = (api.errmsg)(db);
        if p.is_null() {
            "sqlite error".into()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

fn open(api: &Api, path: &str, readonly: bool) -> Result<*mut Sqlite3, String> {
    let encoded = path.replace('\\', "/");
    let uri = if readonly {
        format!("file:{encoded}?mode=ro")
    } else {
        format!("file:{encoded}")
    };
    let c = CString::new(uri).map_err(|_| "bad path".to_string())?;
    let mut db: *mut Sqlite3 = std::ptr::null_mut();
    let flags = if readonly { SQLITE_OPEN_READONLY } else { SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE } | SQLITE_OPEN_URI | SQLITE_OPEN_FULLMUTEX;
    let rc = unsafe { (api.open_v2)(c.as_ptr(), &mut db, flags, std::ptr::null()) };
    if rc != SQLITE_OK || db.is_null() {
        let err = if db.is_null() { format!("open failed ({rc})") } else { last_err(api, db) };
        if !db.is_null() {
            unsafe { (api.close)(db) };
        }
        return Err(err);
    }
    unsafe { (api.busy_timeout)(db, 3000) };
    Ok(db)
}

/// Run one or more SQL statements without parameters (CREATE TABLE, DELETE, ...).
pub fn exec(path: &str, sql: &str) -> Result<(), String> {
    let api = api().ok_or_else(|| "winsqlite3.dll not available".to_string())?;
    let db = open(api, path, false)?;
    let c_sql = CString::new(sql).map_err(|_| "bad sql".to_string())?;
    let mut err: *mut c_char = std::ptr::null_mut();
    let rc = unsafe { (api.exec)(db, c_sql.as_ptr(), std::ptr::null(), std::ptr::null_mut(), &mut err) };
    let msg = if rc != SQLITE_OK && !err.is_null() {
        let s = unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned();
        unsafe { (api.free)(err as *mut c_void) };
        s
    } else {
        String::new()
    };
    unsafe { (api.close)(db) };
    if rc == SQLITE_OK {
        Ok(())
    } else {
        Err(if msg.is_empty() { format!("sqlite error {rc}") } else { msg })
    }
}

pub fn query(path: &str, sql: &str, params: &[&str]) -> Result<Vec<Row>, String> {
    let api = api().ok_or_else(|| "winsqlite3.dll not available".to_string())?;
    let db = open(api, path, true)?;
    let res = run_query(api, db, sql, params);
    unsafe { (api.close)(db) };
    res
}

pub fn query_rw(path: &str, sql: &str, params: &[&str]) -> Result<usize, String> {
    let api = api().ok_or_else(|| "winsqlite3.dll not available".to_string())?;
    let db = open(api, path, false)?;
    let c_sql = CString::new(sql).map_err(|_| "bad sql".to_string())?;
    let mut stmt: *mut Stmt = std::ptr::null_mut();
    let rc = unsafe { (api.prepare_v2)(db, c_sql.as_ptr(), -1, &mut stmt, std::ptr::null_mut()) };
    if rc != SQLITE_OK {
        let e = last_err(api, db);
        unsafe { (api.close)(db) };
        return Err(e);
    }
    for (i, p) in params.iter().enumerate() {
        unsafe {
            (api.bind_text)(stmt, (i + 1) as c_int, p.as_ptr() as *const c_char, p.len() as c_int, SQLITE_TRANSIENT);
        }
    }
    let rc = unsafe { (api.step)(stmt) };
    let changes = unsafe { (api.changes)(db) } as usize;
    let err = if rc == SQLITE_DONE || rc == SQLITE_ROW {
        None
    } else {
        Some(last_err(api, db))
    };
    unsafe {
        (api.finalize)(stmt);
        (api.close)(db);
    }
    match err {
        Some(e) => Err(e),
        None => Ok(changes),
    }
}

fn run_query(api: &Api, db: *mut Sqlite3, sql: &str, params: &[&str]) -> Result<Vec<Row>, String> {
    let c_sql = CString::new(sql).map_err(|_| "bad sql".to_string())?;
    let mut stmt: *mut Stmt = std::ptr::null_mut();
    let rc = unsafe { (api.prepare_v2)(db, c_sql.as_ptr(), -1, &mut stmt, std::ptr::null_mut()) };
    if rc != SQLITE_OK {
        return Err(last_err(api, db));
    }
    for (i, p) in params.iter().enumerate() {
        unsafe {
            (api.bind_text)(stmt, (i + 1) as c_int, p.as_ptr() as *const c_char, p.len() as c_int, SQLITE_TRANSIENT);
        }
    }
    let ncol = unsafe { (api.column_count)(stmt) };
    let mut rows = Vec::new();
    loop {
        let rc = unsafe { (api.step)(stmt) };
        if rc == SQLITE_ROW {
            let mut row: Row = Vec::with_capacity(ncol as usize);
            for c in 0..ncol {
                let typ = unsafe { (api.column_type)(stmt, c) };
                if typ == 5 {
                    row.push(None);
                    continue;
                }
                let val = unsafe {
                    let p = (api.column_text)(stmt, c);
                    let len = (api.column_bytes)(stmt, c);
                    if p.is_null() || len <= 0 {
                        String::new()
                    } else {
                        let slice = std::slice::from_raw_parts(p, len as usize);
                        String::from_utf8_lossy(slice).into_owned()
                    }
                };
                row.push(Some(val));
            }
            rows.push(row);
        } else if rc == SQLITE_DONE {
            break;
        } else {
            let e = last_err(api, db);
            unsafe { (api.finalize)(stmt) };
            return Err(e);
        }
    }
    unsafe { (api.finalize)(stmt) };
    Ok(rows)
}

pub fn col_i64(row: &Row, idx: usize) -> i64 {
    row.get(idx)
        .and_then(|v| v.as_deref())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0)
}

pub fn col_str(row: &Row, idx: usize) -> String {
    row.get(idx).and_then(|v| v.clone()).unwrap_or_default()
}

pub fn col_f64(row: &Row, idx: usize) -> f64 {
    row.get(idx)
        .and_then(|v| v.as_deref())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .unwrap_or(0.0)
}
