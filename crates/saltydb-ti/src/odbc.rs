//! ODBC access for processes (ODBC data sources, `ODBCOpen`, `ODBCOutput`).
//!
//! The ODBC driver manager (`odbc32.dll` on Windows, unixODBC's
//! `libodbc.so.2` elsewhere) is loaded when first needed, so SalTyDB builds
//! and runs without it; processes using ODBC then fail with a clear error.

#![allow(non_snake_case, clippy::upper_case_acronyms)]

use std::ffi::c_void;
use std::sync::OnceLock;

type Handle = *mut c_void;
type Ret = i16;

const SQL_HANDLE_ENV: i16 = 1;
const SQL_HANDLE_DBC: i16 = 2;
const SQL_HANDLE_STMT: i16 = 3;
const SQL_ATTR_ODBC_VERSION: i32 = 200;
const SQL_OV_ODBC3: usize = 3;
const SQL_SUCCESS: Ret = 0;
const SQL_SUCCESS_WITH_INFO: Ret = 1;
const SQL_NO_DATA: Ret = 100;
const SQL_C_WCHAR: i16 = -8;
const SQL_C_DOUBLE: i16 = 8;
const SQL_NULL_DATA: isize = -1;
const SQL_NO_TOTAL: isize = -4;
const SQL_DRIVER_NOPROMPT: u16 = 0;

fn ok(r: Ret) -> bool {
    r == SQL_SUCCESS || r == SQL_SUCCESS_WITH_INFO
}

/// The driver manager's entry points.
struct Api {
    alloc: unsafe extern "system" fn(i16, Handle, *mut Handle) -> Ret,
    free: unsafe extern "system" fn(i16, Handle) -> Ret,
    set_env_attr: unsafe extern "system" fn(Handle, i32, *mut c_void, i32) -> Ret,
    connect: unsafe extern "system" fn(Handle, *const u16, i16, *const u16, i16, *const u16, i16) -> Ret,
    driver_connect:
        unsafe extern "system" fn(Handle, *mut c_void, *const u16, i16, *mut u16, i16, *mut i16, u16) -> Ret,
    disconnect: unsafe extern "system" fn(Handle) -> Ret,
    exec_direct: unsafe extern "system" fn(Handle, *const u16, i32) -> Ret,
    num_result_cols: unsafe extern "system" fn(Handle, *mut i16) -> Ret,
    describe_col: unsafe extern "system" fn(
        Handle,
        u16,
        *mut u16,
        i16,
        *mut i16,
        *mut i16,
        *mut usize,
        *mut i16,
        *mut i16,
    ) -> Ret,
    fetch: unsafe extern "system" fn(Handle) -> Ret,
    get_data: unsafe extern "system" fn(Handle, u16, i16, *mut c_void, isize, *mut isize) -> Ret,
    get_diag_rec: unsafe extern "system" fn(i16, Handle, i16, *mut u16, *mut i32, *mut u16, i16, *mut i16) -> Ret,
}

// The function pointers are plain addresses in a library that stays loaded.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

#[cfg(windows)]
unsafe fn load_library() -> Option<Box<dyn Fn(&str) -> *mut c_void + Send + Sync>> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
    // From the system folder only: with the default search order an
    // odbc32.dll planted in the working folder (or a folder on PATH) would be
    // loaded into the server instead.
    let name: Vec<u16> = "odbc32.dll\0".encode_utf16().collect();
    let lib = LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
    if lib.is_null() {
        return None;
    }
    let lib = lib as usize;
    Some(Box::new(move |sym: &str| {
        let c = format!("{sym}\0");
        GetProcAddress(lib as _, c.as_ptr()).map_or(std::ptr::null_mut(), |f| f as *mut c_void)
    }))
}

#[cfg(target_os = "linux")]
unsafe fn load_library() -> Option<Box<dyn Fn(&str) -> *mut c_void + Send + Sync>> {
    let lib = ["libodbc.so.2\0", "libodbc.so\0"]
        .iter()
        .map(|n| libc::dlopen(n.as_ptr().cast(), libc::RTLD_NOW))
        .find(|h| !h.is_null())?;
    let lib = lib as usize;
    Some(Box::new(move |sym: &str| {
        let c = format!("{sym}\0");
        libc::dlsym(lib as *mut c_void, c.as_ptr().cast())
    }))
}

#[cfg(not(any(windows, target_os = "linux")))]
unsafe fn load_library() -> Option<Box<dyn Fn(&str) -> *mut c_void + Send + Sync>> {
    None
}

// Each pointer becomes the type of the `Api` field it is put in.
#[allow(clippy::missing_transmute_annotations)]
fn api() -> Result<&'static Api, String> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let sym = load_library()?;
        macro_rules! f {
            ($name:literal) => {{
                let p = sym($name);
                if p.is_null() {
                    return None;
                }
                std::mem::transmute::<*mut c_void, _>(p)
            }};
        }
        Some(Api {
            alloc: f!("SQLAllocHandle"),
            free: f!("SQLFreeHandle"),
            set_env_attr: f!("SQLSetEnvAttr"),
            connect: f!("SQLConnectW"),
            driver_connect: f!("SQLDriverConnectW"),
            disconnect: f!("SQLDisconnect"),
            exec_direct: f!("SQLExecDirectW"),
            num_result_cols: f!("SQLNumResultCols"),
            describe_col: f!("SQLDescribeColW"),
            fetch: f!("SQLFetch"),
            get_data: f!("SQLGetData"),
            get_diag_rec: f!("SQLGetDiagRecW"),
        })
    })
    .as_ref()
    .ok_or_else(|| "ODBC is not available (no ODBC driver manager is installed)".to_string())
}

/// Encodes `s` as UTF-16 with a defensive trailing NUL (`0u16`), returning the
/// buffer and its non-NUL code-unit count. Rejects embedded NUL characters.
fn wide_checked(s: &str) -> Result<(Vec<u16>, usize), String> {
    if s.contains('\0') {
        return Err("ODBC string parameter cannot contain NUL bytes".into());
    }
    let mut w: Vec<u16> = s.encode_utf16().collect();
    let units = w.len();
    w.push(0);
    Ok((w, units))
}

pub(crate) fn wide_i16(s: &str) -> Result<(Vec<u16>, i16), String> {
    let (w, units) = wide_checked(s)?;
    let len = i16::try_from(units).map_err(|_| "ODBC connection parameter is too long".to_string())?;
    Ok((w, len))
}

fn wide_i32(s: &str) -> Result<(Vec<u16>, i32), String> {
    let (w, units) = wide_checked(s)?;
    let len = i32::try_from(units).map_err(|_| "ODBC SQL statement is too long".to_string())?;
    Ok((w, len))
}

/// Escapes an ODBC connection-string attribute value inside `{...}` by doubling
/// `}` -> `}}` and rejecting embedded NULs.
fn escape_conn_value(v: &str) -> Result<String, String> {
    if v.contains('\0') {
        return Err("ODBC connection parameter cannot contain NUL bytes".into());
    }
    Ok(format!("{{{}}}", v.replace('}', "}}")))
}

pub(crate) fn build_connection_string(source: &str, user: &str, password: &str) -> Result<String, String> {
    if source.contains('\0') {
        return Err("ODBC connection string cannot contain NUL bytes".into());
    }
    let mut s = source.to_string();
    if !user.is_empty() {
        s.push_str(&format!(";UID={}", escape_conn_value(user)?));
    }
    if !password.is_empty() {
        s.push_str(&format!(";PWD={}", escape_conn_value(password)?));
    }
    Ok(s)
}

/// `SQLState: 42S02 SQLMsg: ...` for the handle's first diagnostic.
fn diag(api: &Api, kind: i16, h: Handle) -> String {
    let mut state = [0u16; 6];
    let mut native = 0i32;
    let mut msg = vec![0u16; 1024];
    let mut len = 0i16;
    let r = unsafe {
        (api.get_diag_rec)(kind, h, 1, state.as_mut_ptr(), &mut native, msg.as_mut_ptr(), msg.len() as i16, &mut len)
    };
    if !ok(r) {
        return String::new();
    }
    let state = String::from_utf16_lossy(&state[..5]);
    let msg = String::from_utf16_lossy(&msg[..(len.max(0) as usize).min(msg.len())]);
    format!("SQLState: {state} SQLMsg: {msg} ")
}

/// An open connection.
pub(crate) struct Connection {
    api: &'static Api,
    env: Handle,
    dbc: Handle,
}

// ODBC handles may move between threads (never used concurrently).
unsafe impl Send for Connection {}

impl Drop for Connection {
    fn drop(&mut self) {
        unsafe {
            (self.api.disconnect)(self.dbc);
            (self.api.free)(SQL_HANDLE_DBC, self.dbc);
            (self.api.free)(SQL_HANDLE_ENV, self.env);
        }
    }
}

impl Connection {
    /// Connects to a data source name, or (a SalTyDB extension) with a full
    /// connection string when `source` contains `=`.
    pub(crate) fn open(source: &str, user: &str, password: &str) -> Result<Connection, String> {
        let api = api()?;
        unsafe {
            let mut env: Handle = std::ptr::null_mut();
            if !ok((api.alloc)(SQL_HANDLE_ENV, std::ptr::null_mut(), &mut env)) {
                return Err("cannot allocate an ODBC environment".into());
            }
            (api.set_env_attr)(env, SQL_ATTR_ODBC_VERSION, SQL_OV_ODBC3 as *mut c_void, 0);
            let mut dbc: Handle = std::ptr::null_mut();
            if !ok((api.alloc)(SQL_HANDLE_DBC, env, &mut dbc)) {
                (api.free)(SQL_HANDLE_ENV, env);
                return Err("cannot allocate an ODBC connection".into());
            }
            let r = if source.contains('=') {
                let s = match build_connection_string(source, user, password) {
                    Ok(s) => s,
                    Err(e) => {
                        (api.free)(SQL_HANDLE_DBC, dbc);
                        (api.free)(SQL_HANDLE_ENV, env);
                        return Err(e);
                    }
                };
                let (w, w_len) = match wide_i16(&s) {
                    Ok(v) => v,
                    Err(e) => {
                        (api.free)(SQL_HANDLE_DBC, dbc);
                        (api.free)(SQL_HANDLE_ENV, env);
                        return Err(e);
                    }
                };
                let mut out_len = 0i16;
                (api.driver_connect)(
                    dbc,
                    std::ptr::null_mut(),
                    w.as_ptr(),
                    w_len,
                    std::ptr::null_mut(),
                    0,
                    &mut out_len,
                    SQL_DRIVER_NOPROMPT,
                )
            } else {
                let ((d, d_len), (u, u_len), (p, p_len)) = match (wide_i16(source), wide_i16(user), wide_i16(password))
                {
                    (Ok(d), Ok(u), Ok(p)) => (d, u, p),
                    (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                        (api.free)(SQL_HANDLE_DBC, dbc);
                        (api.free)(SQL_HANDLE_ENV, env);
                        return Err(e);
                    }
                };
                (api.connect)(dbc, d.as_ptr(), d_len, u.as_ptr(), u_len, p.as_ptr(), p_len)
            };
            if !ok(r) {
                let why = diag(api, SQL_HANDLE_DBC, dbc);
                (api.free)(SQL_HANDLE_DBC, dbc);
                (api.free)(SQL_HANDLE_ENV, env);
                return Err(why);
            }
            Ok(Connection { api, env, dbc })
        }
    }

    fn statement(&self, sql: &str) -> Result<Statement<'_>, String> {
        let api = self.api;
        let (w, w_len) = wide_i32(sql)?;
        unsafe {
            let mut stmt: Handle = std::ptr::null_mut();
            if !ok((api.alloc)(SQL_HANDLE_STMT, self.dbc, &mut stmt)) {
                return Err(diag(api, SQL_HANDLE_DBC, self.dbc));
            }
            let r = (api.exec_direct)(stmt, w.as_ptr(), w_len);
            // A statement without result rows (DDL, DELETE with nothing to delete) may answer NO_DATA.
            if !ok(r) && r != SQL_NO_DATA {
                let why = diag(api, SQL_HANDLE_STMT, stmt);
                (api.free)(SQL_HANDLE_STMT, stmt);
                return Err(why);
            }
            Ok(Statement { conn: self, stmt })
        }
    }

    /// Runs a statement that returns no rows (or whose rows are ignored).
    pub(crate) fn execute(&self, sql: &str) -> Result<(), String> {
        self.statement(sql).map(|_| ())
    }

    /// Runs a query; its rows are read one by one.
    pub(crate) fn query(self, sql: &str) -> Result<Rows, String> {
        let columns = {
            let st = self.statement(sql)?;
            let cols = st.columns()?;
            let stmt = st.stmt;
            std::mem::forget(st);
            (stmt, cols)
        };
        Ok(Rows { stmt: columns.0, numeric: columns.1, conn: self, done: false })
    }
}

struct Statement<'c> {
    conn: &'c Connection,
    stmt: Handle,
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        unsafe {
            (self.conn.api.free)(SQL_HANDLE_STMT, self.stmt);
        }
    }
}

impl Statement<'_> {
    /// Whether each result column is numeric.
    fn columns(&self) -> Result<Vec<bool>, String> {
        let api = self.conn.api;
        let mut n = 0i16;
        unsafe {
            if !ok((api.num_result_cols)(self.stmt, &mut n)) {
                return Err(diag(api, SQL_HANDLE_STMT, self.stmt));
            }
            (1..=n.max(0) as u16)
                .map(|c| {
                    let mut name = [0u16; 256];
                    let (mut name_len, mut ty, mut digits, mut nullable) = (0i16, 0i16, 0i16, 0i16);
                    let mut size = 0usize;
                    let r = (api.describe_col)(
                        self.stmt,
                        c,
                        name.as_mut_ptr(),
                        name.len() as i16,
                        &mut name_len,
                        &mut ty,
                        &mut size,
                        &mut digits,
                        &mut nullable,
                    );
                    // NUMERIC, DECIMAL, INTEGER, SMALLINT, FLOAT, REAL, DOUBLE, BIGINT, TINYINT.
                    Ok(ok(r) && matches!(ty, 2..=8 | -5 | -6))
                })
                .collect()
        }
    }
}

/// A value of a result row.
pub(crate) enum Value {
    Null,
    Number(f64),
    Text(String),
}

/// The rows of a query (the connection closes when they are dropped).
pub(crate) struct Rows {
    conn: Connection,
    stmt: Handle,
    numeric: Vec<bool>,
    done: bool,
}

unsafe impl Send for Rows {}

impl Drop for Rows {
    fn drop(&mut self) {
        unsafe {
            (self.conn.api.free)(SQL_HANDLE_STMT, self.stmt);
        }
    }
}

impl Iterator for Rows {
    type Item = Result<Vec<Value>, String>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let api = self.conn.api;
        unsafe {
            let r = (api.fetch)(self.stmt);
            if r == SQL_NO_DATA {
                self.done = true;
                return None;
            }
            if !ok(r) {
                self.done = true;
                return Some(Err(diag(api, SQL_HANDLE_STMT, self.stmt)));
            }
            let mut row = Vec::with_capacity(self.numeric.len());
            for (i, &numeric) in self.numeric.iter().enumerate() {
                let col = i as u16 + 1;
                let mut ind = 0isize;
                if numeric {
                    let mut v = 0f64;
                    let r = (api.get_data)(self.stmt, col, SQL_C_DOUBLE, (&mut v as *mut f64).cast(), 8, &mut ind);
                    if !ok(r) {
                        return Some(Err(diag(api, SQL_HANDLE_STMT, self.stmt)));
                    }
                    row.push(if ind == SQL_NULL_DATA { Value::Null } else { Value::Number(v) });
                    continue;
                }
                // Text, read in parts until complete.
                let mut text: Vec<u16> = Vec::new();
                let mut buf = vec![0u16; 2048];
                let mut null = false;
                loop {
                    let r = (api.get_data)(
                        self.stmt,
                        col,
                        SQL_C_WCHAR,
                        buf.as_mut_ptr().cast(),
                        (buf.len() * 2) as isize,
                        &mut ind,
                    );
                    if r == SQL_NO_DATA {
                        break;
                    }
                    if !ok(r) {
                        return Some(Err(diag(api, SQL_HANDLE_STMT, self.stmt)));
                    }
                    if ind == SQL_NULL_DATA {
                        null = true;
                        break;
                    }
                    let room = buf.len() - 1;
                    let got = if ind == SQL_NO_TOTAL || ind as usize / 2 > room { room } else { ind as usize / 2 };
                    text.extend_from_slice(&buf[..got]);
                    if r == SQL_SUCCESS {
                        break;
                    }
                }
                row.push(if null { Value::Null } else { Value::Text(String::from_utf16_lossy(&text)) });
            }
            Some(Ok(row))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression [Sec-S10]: ODBC connection strings brace-escape `UID` and `PWD`
    /// (`}` -> `}}`), reject embedded NUL bytes, and reject UTF-16 buffers that
    /// would overflow `SQLSMALLINT` (`i16`).
    #[test]
    fn odbc_connection_string_escapes_credentials_and_guards_lengths() {
        let built = build_connection_string("DRIVER={SQLite3};Database=test.db", "alice;DRIVER=evil", "p}w;DBQ=x")
            .expect("escaped connection string");
        assert_eq!(built, "DRIVER={SQLite3};Database=test.db;UID={alice;DRIVER=evil};PWD={p}}w;DBQ=x}");
        assert!(build_connection_string("DRIVER={SQLite3}", "bad\0user", "pw").is_err());
        assert!(build_connection_string("DRIVER={SQLite3}", "user", "bad\0pw").is_err());
        assert!(wide_i16("ok").is_ok());
        assert!(wide_i16("a\0b").is_err());
        let huge = "x".repeat(i16::MAX as usize + 1);
        assert!(wide_i16(&huge).is_err());
    }
}
