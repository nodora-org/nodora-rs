# nodora-rs

Rust bindings for the [Nodora](https://nodora.org) rule engine.

### Install

Run the following cargo command in your project directory:

```bash
cargo add nodora
```

### Prebuilt targets

- `x86_64-unknown-linux-gnu`
- `aarch64-unknown-linux-gnu`
- `x86_64-apple-darwin`
- `aarch64-apple-darwin`
- `x86_64-pc-windows-gnu`

Other targets build from source (needs Go 1.24+ with cgo). The Windows MSVC targets
are not supported: use the GNU toolchain.

## Usage

```rust
use serde_json::json;

let engine = nodora::Engine::new();

let ruleset = engine.compile(r#"
    rule AdultCheck {
        out is_adult = input.age >= 18
    }
"#)?;

let evaluator = engine.evaluator(&ruleset)?;
let result = evaluator.evaluate("AdultCheck", &json!({ "age": 21 }))?;

assert_eq!(result.outputs["is_adult"], json!(true));
# Ok::<(), nodora::Error>(())
```

Engines and evaluators are `Send` and `Sync`, and meant to be reused: most
applications need a single engine, and one evaluator per ruleset. Evaluators keep
working after their engine is dropped.

Signals emitted by a rule are returned in the result:

```rust
# let result: nodora::EvaluationResult = Default::default();
for signal in &result.emitted_signals {
    println!("{}({:?})", signal.name, signal.args);
}
```

A precompiled ruleset (e.g. the output of `nodora compile`) can be loaded
without recompiling the source:

```rust
# let ruleset_json = "{}";
let ruleset = nodora::Ruleset::from_json(ruleset_json)?;
# Ok::<(), nodora::Error>(())
```

### Input schemas

A rule can declare the shape of its input with a schema (`rule R for T`). Pass
the schema sources to `compile_with_schemas`, as `(name, source)` pairs:

```rust
let engine = nodora::Engine::new();
let ruleset = engine.compile_with_schemas(r#"
    rule AdultCheck for Applicant {
        out is_adult = input.age >= 18
    }
"#, [("app.schema", "Applicant { age: number, name: string }")])?;
# Ok::<(), nodora::Error>(())
```

A rule that reads a field the schema does not declare fails to compile, and
`evaluate` returns an error when a required field is missing or has the wrong
type. Extra fields in the input are allowed.

### Custom functions

Rules can call functions implemented in Rust:

```rust
use nodora::{FunctionSpec, Type};

# let engine = nodora::Engine::new();
engine.register(
    FunctionSpec::new("risk", "score")
        .arg("amount", Type::Number)
        .optional_arg("age", Type::Number)
        .returns(Type::Number),
    |args| {
        let amount: f64 = args.get(0)?;
        let age: Option<f64> = args.get(1)?;
        Ok(if age.is_some_and(|a| a < 25.0) { amount / 50.0 } else { amount / 100.0 })
    },
)?;

let ruleset = engine.compile(r#"
    rule Review {
        out flagged = risk::score(input.amount, input.age) > 10
    }
"#)?;
# Ok::<(), nodora::Error>(())
```

Register functions before compiling the rulesets that use them. If a required
argument is undefined, the function is not called and the result is undefined.

Arguments and results are converted with serde. Return `nodora::Undefined` for a
result that is undefined rather than `null`. Functions return
`Result<T, nodora::BoxError>`, so `?` works with any error. If a function returns
an error, the evaluation fails with `Error::Function`, whose `source` is that
error. If it panics, the panic resumes in the caller of `evaluate`.

Arguments and results cross the native boundary as JSON on every call, so the cost
grows with their size. Pass only the fields the function needs rather than large
objects or arrays.

Functions are called on the thread that evaluates the rule, possibly on several
threads at once. Functions are never called while compiling.

Functions belong to the engine they are registered in, and are provided by the
engine a ruleset is evaluated with, so a ruleset can be tested with fake functions
without recompiling it.

## API

| Item                                                    | Purpose                                    |
| ------------------------------------------------------- | ------------------------------------------ |
| `Engine::compile(src) -> Ruleset`                       | Compile Nodora source to a ruleset.        |
| `Engine::compile_with_schemas(src, schemas) -> Ruleset` | Compile with input schemas.                |
| `Engine::evaluator(&ruleset) -> Evaluator`              | Build a reusable evaluator.                |
| `Engine::register(spec, function)`                      | Register a custom function.                |
| `FunctionSpec`, `Type`                                  | Describe a custom function.                |
| `Args`, `Undefined`, `BoxError`                         | Implement a custom function.               |
| `Ruleset::from_json(json) -> Ruleset`                   | Load a precompiled ruleset.                |
| `Evaluator::evaluate(rule, &input) -> EvaluationResult` | Run a rule against any serializable input. |
| `EvaluationResult { outputs, emitted_signals }`         | Named outputs and emitted signals.         |

## Development

Building inside this repo forces a source build (via `.cargo/config.toml`), so a
Go 1.24+ toolchain with cgo is required for development:

```sh
cargo test                  # build the bridge from source + run the suite
cargo run --example basic   # run the example
```

## License

Apache-2.0.
