use serde_json::json;

#[test]
fn compiles_and_evaluates_a_basic_rule() {
    let engine = nodora::Engine::new();
    let ruleset = engine
        .compile(
            r#"
        rule AdultCheck {
            out is_adult = input.age >= 18
        }
        "#,
        )
        .expect("compile");

    let evaluator = engine.evaluator(&ruleset).expect("evaluator");

    let adult = evaluator
        .evaluate("AdultCheck", &json!({ "age": 21 }))
        .expect("evaluate");
    assert_eq!(adult.outputs["is_adult"], json!(true));

    let minor = evaluator
        .evaluate("AdultCheck", &json!({ "age": 12 }))
        .expect("evaluate");
    assert_eq!(minor.outputs["is_adult"], json!(false));
}

#[test]
fn reuses_one_evaluator_across_inputs() {
    let engine = nodora::Engine::new();
    let ruleset = engine
        .compile(
            r#"
        rule Total {
            out doubled = input.n * 2
        }
        "#,
        )
        .expect("compile");
    let evaluator = engine.evaluator(&ruleset).expect("evaluator");

    for n in 0..5 {
        let r = evaluator
            .evaluate("Total", &json!({ "n": n }))
            .expect("evaluate");
        assert_eq!(r.outputs["doubled"], json!(n * 2));
    }
}

#[test]
fn emits_signals() {
    let engine = nodora::Engine::new();
    let ruleset = engine
        .compile(
            r#"
        signal Greet(name)
        rule Hello {
            emit Greet(input.name)
        }
        "#,
        )
        .expect("compile");

    let result = engine
        .evaluator(&ruleset)
        .expect("evaluator")
        .evaluate("Hello", &json!({ "name": "world" }))
        .expect("evaluate");

    assert_eq!(result.emitted_signals.len(), 1);
    assert_eq!(result.emitted_signals[0].name, "Greet");
    assert_eq!(result.emitted_signals[0].args, vec![json!("world")]);
}

#[test]
fn no_signal_when_condition_false() {
    let engine = nodora::Engine::new();
    let ruleset = engine
        .compile(
            r#"
        signal Alarm(level)
        rule Guard {
            emit Alarm("hot") when input.hot
        }
        "#,
        )
        .expect("compile");
    let evaluator = engine.evaluator(&ruleset).expect("evaluator");

    let quiet = evaluator
        .evaluate("Guard", &json!({ "hot": false }))
        .expect("evaluate");
    assert!(quiet.emitted_signals.is_empty());

    let loud = evaluator
        .evaluate("Guard", &json!({ "hot": true }))
        .expect("evaluate");
    assert_eq!(loud.emitted_signals.len(), 1);
}

#[test]
fn compile_error_is_reported() {
    let err = nodora::Engine::new()
        .compile("rule Broken { out x = }")
        .unwrap_err();
    assert!(matches!(err, nodora::Error::Engine(_)));
}

#[test]
fn roundtrips_ruleset_json() {
    let engine = nodora::Engine::new();
    let ruleset = engine.compile("rule R { out v = 1 + 2 }").expect("compile");
    let json = ruleset.to_json();

    let reloaded = nodora::Ruleset::from_json(&json).expect("reload");
    let result = engine
        .evaluator(&reloaded)
        .expect("evaluator")
        .evaluate("R", &json!({}))
        .expect("evaluate");
    assert_eq!(result.outputs["v"], json!(3));
}

const SCHEMAS: [(&str, &str); 1] = [("test.schema", "T { x: number, u: U }\nU { y: string }")];

#[test]
fn compiles_with_schemas() {
    let engine = nodora::Engine::new();
    let ruleset = engine
        .compile_with_schemas("rule R for T { out r = input.u.y }", SCHEMAS)
        .expect("compile");
    let ruleset = nodora::Ruleset::from_json(&ruleset.to_json()).expect("from_json");
    let evaluator = engine.evaluator(&ruleset).expect("evaluator");

    let result = evaluator
        .evaluate("R", &json!({ "x": 1, "u": { "y": "ok" } }))
        .expect("evaluate");
    assert_eq!(result.outputs["r"], json!("ok"));

    let err = evaluator.evaluate("R", &json!({ "x": "1" })).unwrap_err();
    assert_eq!(
        err.to_string(),
        "nodora: input does not match schema T:\n  \
         input.u: missing required field\n  \
         input.x: expected number, got string"
    );
}

#[test]
fn schema_errors() {
    let engine = nodora::Engine::new();
    let typed = "rule R for T { out r = input.x }";

    let err = engine.compile(typed).unwrap_err().to_string();
    assert!(err.contains("no schema was provided"), "{err}");
    let none: [(&str, &str); 0] = [];
    let err = engine
        .compile_with_schemas(typed, none)
        .unwrap_err()
        .to_string();
    assert!(err.contains("no schema was provided"), "{err}");

    let err = engine
        .compile_with_schemas("rule R for T { out r = input.z }", SCHEMAS)
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown property 'z' on 'input' (T)"), "{err}");

    let bad = [
        ("b.schema", "B { x: Missing }"),
        ("a.schema", "A {\n  x: Missing\n}"),
    ];
    let err = engine.compile_with_schemas(typed, bad).unwrap_err();
    assert_eq!(
        err.to_string(),
        "nodora: b.schema:1:8: unknown type \"Missing\"\na.schema:2:6: unknown type \"Missing\""
    );
}
