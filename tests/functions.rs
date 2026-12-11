use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use nodora::{Args, BoxError, Engine, Error, FunctionSpec, Ruleset, Type, Undefined};
use serde::Serialize;
use serde_json::{Value, json};

const ADD: fn() -> FunctionSpec = || {
    FunctionSpec::new("host", "add")
        .arg("a", Type::Number)
        .arg("b", Type::Number)
        .returns(Type::Number)
};

/// An engine with a single function, `host::f(a?, b?)`.
fn engine_with<F, R>(function: F) -> Engine
where
    F: Fn(&Args) -> Result<R, BoxError> + Send + Sync + 'static,
    R: Serialize + 'static,
{
    let engine = Engine::new();
    engine
        .register(
            FunctionSpec::new("host", "f")
                .optional_arg("a", Type::Any)
                .optional_arg("b", Type::Any),
            function,
        )
        .unwrap();
    engine
}

fn run(engine: &Engine, expression: &str, input: Value) -> nodora::Result<Option<Value>> {
    let ruleset = engine.compile(&format!("rule R {{ out r = {expression} }}"))?;
    let result = engine.evaluator(&ruleset)?.evaluate("R", &input)?;
    Ok(result.outputs.get("r").cloned())
}

fn eval(engine: &Engine, expression: &str) -> nodora::Result<Option<Value>> {
    run(engine, expression, json!({}))
}

#[test]
fn calls_functions() {
    let engine = Engine::new();
    engine
        .register(ADD(), |args| Ok(args.get::<f64>(0)? + args.get::<f64>(1)?))
        .unwrap()
        .register(FunctionSpec::new("", "answer"), |_| Ok(42))
        .unwrap();

    let r = run(
        &engine,
        "host::add(input.x, input.y)",
        json!({ "x": 1.5, "y": 2 }),
    );
    assert_eq!(r.unwrap(), Some(json!(3.5)));
    assert_eq!(
        eval(&engine, "host::add(host::add(1, 2), 3)").unwrap(),
        Some(json!(6))
    );
    assert_eq!(eval(&engine, "answer()").unwrap(), Some(json!(42)));
}

#[test]
fn reads_arguments() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = Arc::clone(&seen);
    let engine = engine_with(move |args| {
        *s.lock().unwrap() = vec![args.len(), args.has(0) as usize, args.has(1) as usize];
        Ok(args.value(0).cloned().unwrap_or(Value::Null))
    });

    for (expression, expected) in [
        ("host::f()", [0, 0, 0]),
        ("host::f(1)", [1, 1, 0]),
        ("host::f(null, 1)", [2, 0, 1]),
        ("host::f(input.missing, 1)", [2, 0, 1]),
        ("host::f(1, input.missing)", [1, 1, 0]),
    ] {
        eval(&engine, expression).unwrap();
        assert_eq!(*seen.lock().unwrap(), expected, "{expression}");
    }

    let text = "čćž 日本 😀 \" <&>";
    let r = run(&engine, "host::f(input.x)", json!({ "x": text })).unwrap();
    assert_eq!(r, Some(json!(text)));
    let r = eval(&engine, r#"host::f({"k": [1, true, null, "a"]})"#).unwrap();
    assert_eq!(r, Some(json!({ "k": [1, true, null, "a"] })));
}

#[test]
fn converts_arguments() {
    let engine = engine_with(|args| {
        let list: Vec<String> = args.get(0)?;
        assert!(matches!(args.get::<String>(0), Err(Error::Argument(_))));
        assert!(matches!(args.get::<String>(1), Err(Error::Argument(_))));
        assert_eq!(args.get::<Option<String>>(1)?, None);
        Ok(list.join("-"))
    });
    assert_eq!(
        eval(&engine, r#"host::f(["a", "b"])"#).unwrap(),
        Some(json!("a-b"))
    );
}

#[test]
fn serializes_results() {
    #[derive(Serialize)]
    struct Score {
        value: i32,
        reasons: Vec<&'static str>,
    }

    let engine = engine_with(|_| {
        Ok(Score {
            value: 7,
            reasons: vec!["new"],
        })
    });
    assert_eq!(
        eval(&engine, "host::f()").unwrap(),
        Some(json!({ "value": 7, "reasons": ["new"] }))
    );
    assert_eq!(
        eval(&engine, "host::f().value + 1").unwrap(),
        Some(json!(8))
    );

    let engine = engine_with(|_| Ok(None::<i32>));
    assert_eq!(eval(&engine, "host::f()").unwrap(), Some(Value::Null));

    let engine = engine_with(|_| Ok(Undefined));
    assert_eq!(eval(&engine, "host::f()").unwrap(), None);
    assert_eq!(
        eval(&engine, "is_defined(host::f())").unwrap(),
        Some(json!(false))
    );
}

#[test]
fn undefined_required_arguments_skip_the_call() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    let engine = Engine::new();
    engine
        .register(ADD(), move |_| Ok(c.fetch_add(1, Ordering::SeqCst)))
        .unwrap();
    assert_eq!(eval(&engine, "host::add(input.missing, 1)").unwrap(), None);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn not_called_while_compiling() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    let engine = Engine::new();
    engine
        .register(ADD(), move |_| Ok(c.fetch_add(1, Ordering::SeqCst)))
        .unwrap();
    engine
        .compile("rule R { out r = host::add(1, 2) }")
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[derive(Debug, thiserror::Error)]
#[error("boom")]
struct Boom;

#[test]
fn errors_fail_the_evaluation() {
    let engine = engine_with(|_| Err::<i32, _>(Boom.into()));
    match eval(&engine, "host::f()") {
        Err(Error::Function { message, source }) => {
            assert!(message.contains("host::f: boom"), "{message}");
            assert!(source.is::<Boom>());
        }
        other => panic!("{other:?}"),
    }

    // not carried over to an unrelated failure
    let evaluator = engine
        .evaluator(&engine.compile("rule R { out v = 1 }").unwrap())
        .unwrap();
    assert!(matches!(
        evaluator.evaluate("Missing", &json!({})),
        Err(Error::Engine(_))
    ));

    let engine = engine_with(|_| Err::<i32, _>("too large".into()));
    let err = eval(&engine, "host::f()").unwrap_err();
    assert!(err.to_string().contains("too large"), "{err}");
}

#[test]
fn panics_resume_in_the_caller() {
    let engine = engine_with(|_| -> Result<i32, BoxError> { panic!("in a function") });
    let payload = std::panic::catch_unwind(|| eval(&engine, "host::f()")).unwrap_err();
    assert_eq!(payload.downcast_ref::<&str>(), Some(&"in a function"));

    // the engine still works
    let engine = engine_with(|_| Ok(1));
    assert_eq!(eval(&engine, "host::f()").unwrap(), Some(json!(1)));
}

#[test]
fn functions_may_evaluate() {
    let engine = Arc::new(Engine::new());
    let weak = Arc::downgrade(&engine);
    engine
        .register(ADD(), |args| Ok(args.get::<i64>(0)? + args.get::<i64>(1)?))
        .unwrap();
    let e = weak.clone();
    engine
        .register(FunctionSpec::new("host", "nested"), move |_| {
            Ok(eval(&e.upgrade().unwrap(), "host::add(20, 22)")?)
        })
        .unwrap();
    engine
        .register(FunctionSpec::new("host", "fails"), |_| {
            Err::<i32, _>(Boom.into())
        })
        .unwrap();
    let e = weak.clone();
    engine
        .register(FunctionSpec::new("host", "recovers"), move |_| {
            assert!(eval(&e.upgrade().unwrap(), "host::fails()").is_err());
            Ok("recovered")
        })
        .unwrap();
    let e = weak.clone();
    engine
        .register(FunctionSpec::new("host", "rethrows"), move |_| {
            Ok(eval(&e.upgrade().unwrap(), "host::fails()")?)
        })
        .unwrap();

    assert_eq!(eval(&engine, "host::nested()").unwrap(), Some(json!(42)));
    assert_eq!(
        eval(&engine, "host::recovers()").unwrap(),
        Some(json!("recovered"))
    );
    match eval(&engine, "host::rethrows()") {
        Err(Error::Function { source, .. }) => match source.downcast_ref::<Error>() {
            Some(Error::Function { source, .. }) => assert!(source.is::<Boom>()),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

#[test]
fn type_checks_calls() {
    let spec = FunctionSpec::new("host", "f")
        .arg(
            "a",
            Type::array(Type::Union(vec![Type::String, Type::Number])),
        )
        .optional_arg("b", Type::Bool)
        .returns(Type::String);
    let engine = Engine::new();
    engine.register(spec, |_| Ok("ok")).unwrap();

    assert_eq!(
        eval(&engine, r#"host::f(["a", 1])"#).unwrap(),
        Some(json!("ok"))
    );
    assert_eq!(
        eval(&engine, "host::f([], true)").unwrap(),
        Some(json!("ok"))
    );
    for bad in [
        "host::f()",
        r#"host::f("a")"#,
        "host::f([], 1)",
        "host::f([]) + 1",
    ] {
        assert!(eval(&engine, bad).is_err(), "{bad}");
    }
    assert_eq!(
        Type::array(Type::Union(vec![Type::String, Type::Number])).to_string(),
        "array<string|number>"
    );
}

#[test]
fn rejects_invalid_registrations() {
    let engine = Engine::new();
    engine.register(ADD(), |_| Ok(1)).unwrap();
    assert!(engine.register(ADD(), |_| Ok(2)).is_err());
    assert!(
        engine
            .register(FunctionSpec::new("math", "abs"), |_| Ok(2))
            .is_err()
    );
    assert!(
        engine
            .register(FunctionSpec::new("", ""), |_| Ok(2))
            .is_err()
    );
    assert!(
        engine
            .register(
                FunctionSpec::new("host", "g").returns(Type::Union(vec![])),
                |_| Ok(2)
            )
            .is_err()
    );
    assert_eq!(eval(&engine, "host::add(1, 1)").unwrap(), Some(json!(1)));
}

#[test]
fn engines_are_isolated() {
    let a = engine_with(|_| Ok("a"));
    let b = engine_with(|_| Ok("b"));
    let none = Engine::new();
    assert_eq!(eval(&a, "host::f()").unwrap(), Some(json!("a")));
    assert_eq!(eval(&b, "host::f()").unwrap(), Some(json!("b")));
    let err = eval(&none, "host::f()").unwrap_err();
    assert!(
        err.to_string().contains("undefined function 'host::f'"),
        "{err}"
    );
    assert_eq!(eval(&none, "math::abs(-1)").unwrap(), Some(json!(1)));
}

#[test]
fn evaluating_engine_provides_the_functions() {
    let real = engine_with(|_| Ok("real"));
    let fake = engine_with(|_| Ok("fake"));
    let ruleset = real.compile("rule R { out r = host::f() }").unwrap();
    let a = real.evaluator(&ruleset).unwrap();
    let b = fake
        .evaluator(&Ruleset::from_json(&ruleset.to_json()).unwrap())
        .unwrap();
    assert_eq!(
        a.evaluate("R", &json!({})).unwrap().outputs["r"],
        json!("real")
    );
    assert_eq!(
        b.evaluate("R", &json!({})).unwrap().outputs["r"],
        json!("fake")
    );
}

#[test]
fn evaluators_outlive_their_engine() {
    let evaluator = {
        let engine = engine_with(|_| Ok("ok"));
        engine
            .evaluator(&engine.compile("rule R { out r = host::f() }").unwrap())
            .unwrap()
    };
    assert_eq!(
        evaluator.evaluate("R", &json!({})).unwrap().outputs["r"],
        json!("ok")
    );
}

#[test]
fn functions_are_dropped_with_the_engine_and_its_evaluators() {
    let payload = Arc::new(());
    let p = Arc::clone(&payload);
    let engine = engine_with(move |_| Ok(Arc::strong_count(&p)));
    let evaluator = engine
        .evaluator(&engine.compile("rule R { out r = host::f() }").unwrap())
        .unwrap();
    drop(engine);
    assert_eq!(Arc::strong_count(&payload), 2);
    assert!(evaluator.evaluate("R", &json!({})).is_ok());
    drop(evaluator);
    assert_eq!(Arc::strong_count(&payload), 1);
}

#[test]
fn calls_functions_concurrently() {
    let engine = Arc::new(Engine::new());
    engine
        .register(ADD(), |args| {
            let (a, b) = (args.get::<i64>(0)?, args.get::<i64>(1)?);
            if b % 100 == 99 {
                return Err(format!("{a}:{b}").into());
            }
            Ok(a + b)
        })
        .unwrap();
    let ruleset = engine
        .compile("rule R { out r = host::add(input.a, input.b) }")
        .unwrap();
    let evaluator = Arc::new(engine.evaluator(&ruleset).unwrap());

    let threads: Vec<_> = (0..16)
        .map(|a| {
            let evaluator = Arc::clone(&evaluator);
            let engine = Arc::clone(&engine);
            thread::spawn(move || {
                for b in 0..2000 {
                    let result = evaluator.evaluate("R", &json!({ "a": a, "b": b }));
                    if b % 100 == 99 {
                        match result {
                            Err(Error::Function { source, .. }) => {
                                assert_eq!(source.to_string(), format!("{a}:{b}"))
                            }
                            other => panic!("{other:?}"),
                        }
                    } else {
                        assert_eq!(result.unwrap().outputs["r"], json!(a + b));
                    }
                    if b % 500 == 0 {
                        let name = format!("f{a}_{b}");
                        engine
                            .register(FunctionSpec::new("host", &name), |_| Ok(()))
                            .unwrap();
                        engine
                            .compile(&format!("rule R {{ out r = host::{name}() }}"))
                            .unwrap();
                    }
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
}

fn _engines_and_evaluators_are_send_and_sync() {
    fn check<T: Send + Sync>() {}
    check::<Engine>();
    check::<nodora::Evaluator>();
}
