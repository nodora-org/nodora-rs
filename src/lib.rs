//! Rust bindings for the [Nodora](https://nodora.org) rule engine.
//!
//! ```
//! use serde_json::json;
//!
//! let engine = nodora::Engine::new();
//! let ruleset = engine.compile("rule AdultCheck { out is_adult = input.age >= 18 }")?;
//! let evaluator = engine.evaluator(&ruleset)?;
//!
//! let result = evaluator.evaluate("AdultCheck", &json!({ "age": 21 }))?;
//! assert_eq!(result.outputs["is_adult"], json!(true));
//! # Ok::<(), nodora::Error>(())
//! ```

use std::ffi::{CStr, CString, c_char, c_longlong};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

mod functions;

use functions::FunctionTable;
pub use functions::{Args, BoxError, FunctionSpec, Type, Undefined};

mod ffi {
    use super::{c_char, c_longlong};

    pub type HostFn = extern "C" fn(fn_id: c_longlong, args: *const c_char) -> *mut c_char;

    unsafe extern "C" {
        pub fn NodoraNewEngine() -> c_longlong;
        pub fn NodoraDestroyEngine(engine: c_longlong);
        pub fn NodoraEngineRegisterFunction(
            engine: c_longlong,
            spec_json: *const c_char,
            fn_id: c_longlong,
            cb: HostFn,
        ) -> *mut c_char;
        pub fn NodoraEngineCompile(engine: c_longlong, src: *const c_char) -> *mut c_char;
        pub fn NodoraEngineCompileWithSchemas(
            engine: c_longlong,
            src: *const c_char,
            schemas_json: *const c_char,
        ) -> *mut c_char;
        pub fn NodoraEngineNewEvaluator(
            engine: c_longlong,
            ruleset_json: *const c_char,
        ) -> *mut c_char;
        pub fn NodoraEvaluate(
            id: c_longlong,
            rule_name: *const c_char,
            input_json: *const c_char,
        ) -> *mut c_char;
        pub fn NodoraDestroyEvaluator(id: c_longlong);
        pub fn NodoraAlloc(size: c_longlong) -> *mut c_char;
        pub fn NodoraFree(p: *mut c_char);
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("nodora: {0}")]
    Engine(String),
    /// A custom function failed. `source` is what it returned.
    #[error("nodora: {message}")]
    Function {
        message: String,
        #[source]
        source: BoxError,
    },
    /// An argument of a custom function could not be read.
    #[error("{0}")]
    Argument(String),
    #[error("invalid argument: contains interior NUL byte")]
    NulByte(#[from] std::ffi::NulError),
    #[error("failed to serialize input: {0}")]
    SerializeInput(serde_json::Error),
    #[error("malformed response from engine: {0}")]
    MalformedResponse(String),
    #[error("engine returned a null response")]
    NullResponse,
}

pub type Result<T> = std::result::Result<T, Error>;

/// Compiles and evaluates rulesets, with the built-in functions and the custom
/// functions registered in it, which other engines do not see. Most applications
/// need a single engine.
///
/// Engines are `Send` and `Sync`. Evaluators keep working after their engine is
/// dropped.
#[derive(Debug)]
pub struct Engine {
    id: i64,
    functions: Arc<FunctionTable>,
}

impl Engine {
    pub fn new() -> Engine {
        Engine {
            id: unsafe { ffi::NodoraNewEngine() },
            functions: Arc::default(),
        }
    }

    /// Compiles Nodora source.
    pub fn compile(&self, src: &str) -> Result<Ruleset> {
        let src = CString::new(src)?;
        let data = call(|| unsafe { ffi::NodoraEngineCompile(self.id, src.as_ptr()) })?;
        Ok(Ruleset { value: data })
    }

    /// Compiles Nodora source with the schemas its rules declare their input with
    /// (`rule R for Applicant { ... }`). `schemas` are `(name, source)` pairs.
    pub fn compile_with_schemas<N, S>(
        &self,
        src: &str,
        schemas: impl IntoIterator<Item = (N, S)>,
    ) -> Result<Ruleset>
    where
        N: AsRef<str>,
        S: AsRef<str>,
    {
        let src = CString::new(src)?;
        let schemas_json = schemas_json(schemas).map(CString::new).transpose()?;
        let schemas_ptr = schemas_json
            .as_ref()
            .map_or(std::ptr::null(), |s| s.as_ptr());
        let data = call(|| unsafe {
            ffi::NodoraEngineCompileWithSchemas(self.id, src.as_ptr(), schemas_ptr)
        })?;
        Ok(Ruleset { value: data })
    }

    /// Builds a reusable evaluator for `ruleset`. It calls the functions of this
    /// engine, whichever engine compiled the ruleset.
    pub fn evaluator(&self, ruleset: &Ruleset) -> Result<Evaluator> {
        let ruleset_json = CString::new(ruleset.to_json())?;
        let data =
            call(|| unsafe { ffi::NodoraEngineNewEvaluator(self.id, ruleset_json.as_ptr()) })?;
        let id = data
            .as_i64()
            .ok_or_else(|| Error::MalformedResponse("expected evaluator handle".into()))?;
        Ok(Evaluator {
            id,
            _functions: Arc::clone(&self.functions),
        })
    }

    /// Registers a custom function that rulesets can call. Register functions
    /// before compiling the rulesets that use them.
    ///
    /// The function is called on the thread that evaluates the rule, possibly on
    /// several threads at once. Its result is serialized with serde, and is not
    /// checked against the declared type; return [`Undefined`] for `undefined`.
    /// If it returns an error, the evaluation fails with [`Error::Function`]; if it
    /// panics, the panic resumes in the caller of [`Evaluator::evaluate`].
    ///
    /// ```
    /// use nodora::{Engine, FunctionSpec, Type};
    ///
    /// let engine = Engine::new();
    /// engine.register(
    ///     FunctionSpec::new("host", "add")
    ///         .arg("a", Type::Number)
    ///         .arg("b", Type::Number)
    ///         .returns(Type::Number),
    ///     |args| Ok(args.get::<f64>(0)? + args.get::<f64>(1)?),
    /// )?;
    /// # Ok::<(), nodora::Error>(())
    /// ```
    ///
    /// Fails if the engine already has a function of that name, including a
    /// built-in one.
    pub fn register<F, R>(&self, spec: FunctionSpec, function: F) -> Result<&Engine>
    where
        F: Fn(&Args) -> std::result::Result<R, BoxError> + Send + Sync + 'static,
        R: Serialize + 'static,
    {
        let spec_json = CString::new(spec.to_json())?;
        let fn_id = self.functions.add(function);
        let result = call(|| unsafe {
            ffi::NodoraEngineRegisterFunction(
                self.id,
                spec_json.as_ptr(),
                fn_id,
                functions::call_host,
            )
        });
        if let Err(e) = result {
            self.functions.remove(fn_id);
            return Err(e);
        }
        Ok(self)
    }
}

impl Default for Engine {
    fn default() -> Self {
        Engine::new()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        unsafe { ffi::NodoraDestroyEngine(self.id) }
    }
}

/// A compiled ruleset. It refers to functions by name: their implementations are
/// those of the engine it is evaluated with.
#[derive(Debug, Clone)]
pub struct Ruleset {
    value: Value,
}

impl Ruleset {
    /// Loads a precompiled ruleset (for example the output of `nodora compile`)
    /// without recompiling the source.
    pub fn from_json(json: &str) -> Result<Ruleset> {
        let value: Value =
            serde_json::from_str(json).map_err(|e| Error::MalformedResponse(e.to_string()))?;
        Ok(Ruleset { value })
    }

    pub fn as_value(&self) -> &Value {
        &self.value
    }

    pub fn to_json(&self) -> String {
        self.value.to_string()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EvaluationResult {
    #[serde(default)]
    pub outputs: serde_json::Map<String, Value>,
    #[serde(default)]
    pub emitted_signals: Vec<EmittedSignal>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmittedSignal {
    pub name: String,
    #[serde(default)]
    pub args: Vec<Value>,
}

/// A reusable evaluator, built by [`Engine::evaluator`]. Evaluators are `Send` and
/// `Sync`, and may be used from several threads at once.
#[derive(Debug)]
pub struct Evaluator {
    id: i64,
    // Keeps the functions alive, even if the engine is gone.
    _functions: Arc<FunctionTable>,
}

impl Evaluator {
    pub fn evaluate<I>(&self, rule: &str, input: &I) -> Result<EvaluationResult>
    where
        I: Serialize + ?Sized,
    {
        let input_json = serde_json::to_string(input).map_err(Error::SerializeInput)?;
        let rule_c = CString::new(rule)?;
        let input_c = CString::new(input_json)?;
        let data = functions::with_failures(|| {
            call(|| unsafe { ffi::NodoraEvaluate(self.id, rule_c.as_ptr(), input_c.as_ptr()) })
        })?;
        serde_json::from_value(data).map_err(|e| Error::MalformedResponse(e.to_string()))
    }
}

impl Drop for Evaluator {
    fn drop(&mut self) {
        unsafe { ffi::NodoraDestroyEvaluator(self.id) }
    }
}

/// Encodes schemas as a JSON object, keeping their order, or `None` if there are
/// none.
fn schemas_json<N, S>(schemas: impl IntoIterator<Item = (N, S)>) -> Option<String>
where
    N: AsRef<str>,
    S: AsRef<str>,
{
    let mut json = String::from("{");
    for (name, source) in schemas {
        if json.len() > 1 {
            json.push(',');
        }
        json.push_str(&Value::from(name.as_ref()).to_string());
        json.push(':');
        json.push_str(&Value::from(source.as_ref()).to_string());
    }
    if json.len() == 1 {
        return None;
    }
    json.push('}');
    Some(json)
}

/// invokes an FFI function that returns a `{"data": ...}` / `{"error": ...}`
/// JSON envelope as an owned C string, frees that string, and unwraps the
/// envelope into the inner `data` value
fn call<F>(f: F) -> Result<Value>
where
    F: FnOnce() -> *mut c_char,
{
    let ptr = f();
    if ptr.is_null() {
        return Err(Error::NullResponse);
    }

    let json = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned();
    unsafe { ffi::NodoraFree(ptr) };

    let mut envelope: Value =
        serde_json::from_str(&json).map_err(|e| Error::MalformedResponse(e.to_string()))?;
    if let Some(err) = envelope.get("error").and_then(Value::as_str) {
        return Err(Error::Engine(err.to_string()));
    }
    match envelope.get_mut("data") {
        Some(data) => Ok(data.take()),
        None => Err(Error::MalformedResponse("missing `data` field".into())),
    }
}

// The examples in the README are tested too.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
