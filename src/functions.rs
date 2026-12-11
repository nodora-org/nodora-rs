//! Custom functions: rulesets call them, the engine calls back into Rust.

use std::any::Any;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_longlong};
use std::fmt;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock, Weak};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::{Error, Result, ffi};

/// The error a custom function returns. Anything that implements
/// [`std::error::Error`] converts to it with `?`, and so do strings:
/// `Err("too large".into())`.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The type of an argument or result in a [`FunctionSpec`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Type {
    String,
    Number,
    Bool,
    Object,
    Any,
    /// An array of the given type.
    Array(Box<Type>),
    /// Any one of the given types.
    Union(Vec<Type>),
}

impl Type {
    /// An array of `element`.
    pub fn array(element: Type) -> Type {
        Type::Array(Box::new(element))
    }
}

/// For example `array<string|number>`.
impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Type::String => f.write_str("string"),
            Type::Number => f.write_str("number"),
            Type::Bool => f.write_str("bool"),
            Type::Object => f.write_str("object"),
            Type::Any => f.write_str("any"),
            Type::Array(element) => write!(f, "array<{element}>"),
            Type::Union(types) => {
                for (i, t) in types.iter().enumerate() {
                    if i > 0 {
                        f.write_str("|")?;
                    }
                    write!(f, "{t}")?;
                }
                Ok(())
            }
        }
    }
}

/// The name and signature of a custom function, see [`Engine::register`](crate::Engine::register).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionSpec {
    namespace: String,
    name: String,
    args: Vec<(String, Type, bool)>,
    returns: Type,
}

impl FunctionSpec {
    /// A function that rulesets call as `namespace::name(...)`, or as `name(...)`
    /// if `namespace` is empty.
    pub fn new(namespace: impl Into<String>, name: impl Into<String>) -> FunctionSpec {
        FunctionSpec {
            namespace: namespace.into(),
            name: name.into(),
            args: Vec::new(),
            returns: Type::Any,
        }
    }

    /// Adds a required argument. If it is undefined, the function is not called,
    /// and its result is undefined.
    pub fn arg(mut self, name: impl Into<String>, ty: Type) -> FunctionSpec {
        self.args.push((name.into(), ty, true));
        self
    }

    /// Adds an argument that may be left out.
    pub fn optional_arg(mut self, name: impl Into<String>, ty: Type) -> FunctionSpec {
        self.args.push((name.into(), ty, false));
        self
    }

    /// Sets the type of the result, [`Type::Any`] by default.
    pub fn returns(mut self, ty: Type) -> FunctionSpec {
        self.returns = ty;
        self
    }

    pub(crate) fn to_json(&self) -> String {
        let args: Vec<Value> = self
            .args
            .iter()
            .map(|(name, ty, required)| {
                serde_json::json!({ "name": name, "type": ty.to_string(), "required": required })
            })
            .collect();
        serde_json::json!({
            "namespace": self.namespace,
            "name": self.name,
            "args": args,
            "returnType": self.returns.to_string(),
        })
        .to_string()
    }
}

/// Returned by a custom function to produce `undefined` rather than `null`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Undefined;

/// The positional arguments of a call to a custom function.
#[derive(Debug, Clone)]
pub struct Args {
    values: Vec<Value>,
}

impl Args {
    /// The number of arguments. Optional ones that were left out at the end do not
    /// count.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Whether there is an argument at `index`, other than `null`.
    pub fn has(&self, index: usize) -> bool {
        self.values.get(index).is_some_and(|v| !v.is_null())
    }

    /// The argument at `index` as a JSON value.
    pub fn value(&self, index: usize) -> Option<&Value> {
        self.values.get(index)
    }

    /// Reads the argument at `index`. Read an optional one as an `Option`.
    pub fn get<T: DeserializeOwned>(&self, index: usize) -> Result<T> {
        // one that was left out reads as null, so as None for an Option
        let value = self.values.get(index).cloned().unwrap_or(Value::Null);
        let missing = index >= self.values.len();
        T::deserialize(value).map_err(|e| {
            Error::Argument(if missing {
                format!("argument {index}: missing ({} given)", self.values.len())
            } else {
                format!("argument {index}: {e}")
            })
        })
    }
}

type Function = Box<dyn Fn(&Args) -> std::result::Result<Option<Value>, BoxError> + Send + Sync>;

struct Entry {
    id: i64,
    function: Function,
}

impl Drop for Entry {
    fn drop(&mut self) {
        if let Ok(mut by_id) = BY_ID.write() {
            by_id.remove(&self.id);
        }
    }
}

// The engine identifies functions by id. Ids are resolved through weak references,
// so functions live as long as their engine or any of its evaluators.
static BY_ID: LazyLock<RwLock<HashMap<i64, Weak<Entry>>>> = LazyLock::new(Default::default);
static LAST_ID: AtomicI64 = AtomicI64::new(0);

/// The custom functions of an engine, shared with its evaluators.
#[derive(Default)]
pub(crate) struct FunctionTable {
    entries: Mutex<Vec<Arc<Entry>>>,
}

impl fmt::Debug for FunctionTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.entries.lock().map(|e| e.len()).unwrap_or(0);
        f.debug_struct("FunctionTable")
            .field("functions", &count)
            .finish()
    }
}

impl FunctionTable {
    pub(crate) fn add<F, R>(&self, function: F) -> i64
    where
        F: Fn(&Args) -> std::result::Result<R, BoxError> + Send + Sync + 'static,
        R: Serialize + 'static,
    {
        let id = LAST_ID.fetch_add(1, Ordering::Relaxed) + 1;
        let function: Function = Box::new(move |args| {
            let result = function(args)?;
            if (&result as &dyn Any).is::<Undefined>() {
                Ok(None)
            } else {
                Ok(Some(serde_json::to_value(&result)?))
            }
        });
        let entry = Arc::new(Entry { id, function });
        BY_ID.write().unwrap().insert(id, Arc::downgrade(&entry));
        self.entries.lock().unwrap().push(entry);
        id
    }

    pub(crate) fn remove(&self, id: i64) {
        self.entries.lock().unwrap().retain(|e| e.id != id);
    }
}

enum Failure {
    Error(BoxError),
    Panic(Box<dyn Any + Send>),
}

thread_local! {
    // What the function called last on this thread failed with, until the
    // evaluation that called it has failed because of it.
    static FAILURE: RefCell<Option<Failure>> = const { RefCell::new(None) };
}

/// Runs an evaluation, adding to its error what a function failed with. A panic
/// resumes here.
pub(crate) fn with_failures<T>(evaluation: impl FnOnce() -> Result<T>) -> Result<T> {
    let result = evaluation();
    let failure = FAILURE.with(|f| f.borrow_mut().take());
    match (result, failure) {
        (Err(_), Some(Failure::Panic(payload))) => panic::resume_unwind(payload),
        (Err(Error::Engine(message)), Some(Failure::Error(source))) => {
            Err(Error::Function { message, source })
        }
        (result, _) => result,
    }
}

/// Called by the engine for every custom function. Nothing may unwind out of it.
pub(crate) extern "C" fn call_host(fn_id: c_longlong, args: *const c_char) -> *mut c_char {
    let response =
        panic::catch_unwind(AssertUnwindSafe(|| invoke(fn_id, args))).unwrap_or_else(|payload| {
            FAILURE.with(|f| *f.borrow_mut() = Some(Failure::Panic(payload)));
            error_response("function panicked")
        });
    allocate(&response)
}

fn invoke(fn_id: i64, args: *const c_char) -> String {
    // The read lock is released before the call: the function may register more.
    let entry = BY_ID.read().unwrap().get(&fn_id).and_then(Weak::upgrade);
    let Some(entry) = entry else {
        return error_response("function is no longer available");
    };

    let args = unsafe { CStr::from_ptr(args) }.to_bytes();
    let values = match serde_json::from_slice(args) {
        Ok(values) => values,
        Err(e) => return error_response(&format!("malformed arguments: {e}")),
    };

    match (entry.function)(&Args { values }) {
        Ok(None) => "{}".to_string(),
        Ok(Some(value)) => serde_json::json!({ "data": value }).to_string(),
        Err(e) => {
            let message = e.to_string();
            FAILURE.with(|f| *f.borrow_mut() = Some(Failure::Error(e)));
            error_response(&message)
        }
    }
}

fn error_response(message: &str) -> String {
    serde_json::json!({ "error": message }).to_string()
}

// The engine frees the result, so it must come from NodoraAlloc.
fn allocate(json: &str) -> *mut c_char {
    let bytes = json.as_bytes();
    unsafe {
        let p = ffi::NodoraAlloc(bytes.len() as c_longlong + 1);
        if !p.is_null() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.cast(), bytes.len());
            *p.add(bytes.len()) = 0;
        }
        p
    }
}
