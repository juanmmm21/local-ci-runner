// Los helpers de los tests de integración no llevan #[test], así que el permiso de clippy.toml no les llega.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use lcr_workflow::expr::{
    Contexts, EvalEnv, ExprError, ExprValue, JobStatus, Segment, evaluate, evaluate_condition,
    evaluate_value, parse_expression, render, split_template,
};
use serde_json::json;

fn contexts() -> Contexts {
    let mut contexts = Contexts::new();
    contexts.insert(
        "github",
        ExprValue::from(json!({
            "event_name": "push",
            "ref": "refs/heads/main",
            "repository": "juanmmm21/local-ci-runner",
            "event": {
                "head_commit": { "message": "fix(cli): [skip ci] typo" },
                "issue": {
                    "labels": [
                        { "name": "bug", "color": "red" },
                        { "name": "triage" },
                        { "color": "blue" }
                    ]
                }
            }
        })),
    );
    contexts.insert(
        "matrix",
        ExprValue::from(
            json!({ "os": "ubuntu-latest", "python-version": "3.13", "experimental": false }),
        ),
    );
    contexts.insert(
        "env",
        ExprValue::from(json!({ "RETRIES": "3", "EMPTY": "" })),
    );
    contexts.insert(
        "needs",
        ExprValue::from(
            json!({ "setup": { "outputs": { "matrix": "{\"include\":[{\"n\":1},{\"n\":2}]}" } } }),
        ),
    );
    contexts
}

fn eval(source: &str) -> ExprValue {
    let contexts = contexts();
    let env = EvalEnv::new(&contexts);
    let expr = parse_expression(source).unwrap_or_else(|error| panic!("{source}: {error}"));
    evaluate(&expr, &env).unwrap_or_else(|error| panic!("{source}: {error}"))
}

fn eval_err(source: &str) -> ExprError {
    let contexts = contexts();
    let env = EvalEnv::new(&contexts);
    match parse_expression(source) {
        Err(error) => error,
        Ok(expr) => evaluate(&expr, &env).expect_err(source),
    }
}

fn truthy(source: &str) -> bool {
    eval(source).is_truthy()
}

#[test]
fn literals() {
    assert_eq!(eval("null"), ExprValue::Null);
    assert_eq!(eval("true"), ExprValue::Bool(true));
    assert_eq!(eval("711"), ExprValue::Number(711.0));
    assert_eq!(eval("-9.2"), ExprValue::Number(-9.2));
    assert_eq!(eval("0xff"), ExprValue::Number(255.0));
    assert_eq!(eval("-2.99e-2"), ExprValue::Number(-0.0299));
    assert_eq!(
        eval("'Mona the Octocat'"),
        ExprValue::string("Mona the Octocat")
    );
    assert_eq!(
        eval("'It''s open source!'"),
        ExprValue::string("It's open source!")
    );
}

#[test]
fn context_access_is_case_insensitive() {
    assert_eq!(eval("github.event_name"), ExprValue::string("push"));
    assert_eq!(eval("GitHub.Event_Name"), ExprValue::string("push"));
    assert_eq!(eval("matrix['python-version']"), ExprValue::string("3.13"));
    assert_eq!(eval("matrix.python-version"), ExprValue::string("3.13"));
    assert_eq!(eval("github.event.missing.deeper"), ExprValue::Null);
    assert_eq!(eval("inputs.anything"), ExprValue::Null);
    assert_eq!(
        eval_err("nope.x"),
        ExprError::UnknownContext("nope".to_owned())
    );
}

#[test]
fn forbidden_contexts_are_errors_not_empty_values() {
    let mut contexts = contexts();
    contexts.insert("secrets", ExprValue::from(json!({ "TOKEN": "x" })));
    contexts.forbid("Secrets");
    let env = EvalEnv::new(&contexts);
    let expr = parse_expression("secrets.TOKEN").expect("parse");
    assert_eq!(
        evaluate(&expr, &env),
        Err(ExprError::UnknownContext("secrets".to_owned()))
    );
    // Los demás siguen ahí.
    let expr = parse_expression("github.event_name").expect("parse");
    assert_eq!(evaluate(&expr, &env), Ok(ExprValue::string("push")));
}

#[test]
fn object_filters() {
    assert_eq!(
        eval("github.event.issue.labels.*.name"),
        ExprValue::from(json!(["bug", "triage"]))
    );
    assert!(truthy("contains(github.event.issue.labels.*.name, 'bug')"));
    assert!(!truthy(
        "contains(github.event.issue.labels.*.name, 'wontfix')"
    ));
    assert_eq!(
        eval("github.event.issue.labels[0].name"),
        ExprValue::string("bug")
    );
    assert_eq!(
        eval("github.event.issue.labels[*].color"),
        ExprValue::from(json!(["red", "blue"]))
    );
}

#[test]
fn operators_follow_actions_coercion() {
    // Ejemplos de la tabla de igualdad de la documentación de GitHub.
    assert!(truthy("null == 0"));
    assert!(truthy("true == 1"));
    assert!(truthy("'' == 0"));
    assert!(truthy("'0x10' == 16"));
    assert!(truthy("'ABC' == 'abc'"));
    assert!(!truthy("'abc' == 0"));
    assert!(!truthy("NaN == NaN"));
    assert!(truthy("env.RETRIES > 2"));
    assert!(truthy("'b' > 'A'"));
    assert!(!truthy("'x' < 1"));
    assert!(!truthy("'x' >= 1"));
    assert!(truthy("!matrix.experimental"));
    assert!(truthy("!env.EMPTY"));
}

#[test]
fn logical_operators_return_operands() {
    assert_eq!(
        eval("env.EMPTY || 'fallback'"),
        ExprValue::string("fallback")
    );
    assert_eq!(
        eval("matrix.os || 'fallback'"),
        ExprValue::string("ubuntu-latest")
    );
    assert_eq!(
        eval("matrix.experimental && 'never'"),
        ExprValue::Bool(false)
    );
    assert_eq!(
        eval("github.ref == 'refs/heads/main' && 'prod' || 'dev'"),
        ExprValue::string("prod")
    );
    assert!(truthy(
        "github.event_name == 'push' && (matrix.os == 'windows-latest' || startsWith(matrix.os, 'ubuntu'))"
    ));
}

#[test]
fn string_functions() {
    assert!(truthy("contains('Hello world', 'llo')"));
    assert!(truthy(
        "contains(github.event.head_commit.message, '[SKIP CI]')"
    ));
    assert!(truthy(
        "contains(fromJSON('[\"push\", \"pull_request\"]'), github.event_name)"
    ));
    assert!(truthy("startsWith('Hello world', 'he')"));
    assert!(truthy("endsWith('Hello world', 'LD')"));
    assert_eq!(
        eval("format('Hello {0} {1} {2}', 'Mona', 'the', 'Octocat')"),
        ExprValue::string("Hello Mona the Octocat")
    );
    assert_eq!(
        eval("format('{{Hello {0} {1} {2}!}}', 'Mona', 'the', 'Octocat')"),
        ExprValue::string("{Hello Mona the Octocat!}")
    );
    assert_eq!(
        eval("join(fromJSON('[\"a\", \"b\"]'), ', ')"),
        ExprValue::string("a, b")
    );
    assert_eq!(
        eval("join(fromJSON('[1, true, null]'))"),
        ExprValue::string("1,true,")
    );
    assert_eq!(eval("join('plain')"), ExprValue::string("plain"));
}

#[test]
fn json_functions() {
    assert_eq!(
        eval("toJSON(matrix.os)"),
        ExprValue::string("\"ubuntu-latest\"")
    );
    assert_eq!(
        eval("toJSON(fromJSON('{\"a\": [1, 2]}'))"),
        ExprValue::string("{\n  \"a\": [\n    1,\n    2\n  ]\n}")
    );
    assert_eq!(eval("fromJSON('3')"), ExprValue::Number(3.0));
    assert_eq!(
        eval("fromJSON(needs.setup.outputs.matrix).include[1].n"),
        ExprValue::Number(2.0)
    );
    assert!(matches!(
        eval_err("fromJSON('{nope')"),
        ExprError::Function { .. }
    ));
}

#[test]
fn case_function() {
    assert_eq!(
        eval(
            "case(github.ref == 'refs/heads/main', 'production', github.ref == 'refs/heads/dev', 'staging', 'none')"
        ),
        ExprValue::string("production")
    );
    assert_eq!(
        eval("case(false, 'a', 'default')"),
        ExprValue::string("default")
    );
    assert!(matches!(
        eval_err("case(true, 'a')"),
        ExprError::Function { .. }
    ));
    assert!(matches!(
        eval_err("case('x', 'a', 'b')"),
        ExprError::Function { .. }
    ));
}

#[test]
fn function_errors() {
    assert_eq!(
        eval_err("frobnicate(1)"),
        ExprError::UnknownFunction("frobnicate".to_owned())
    );
    assert!(matches!(
        eval_err("contains('a')"),
        ExprError::Arity { found: 1, .. }
    ));
    assert!(matches!(
        eval_err("hashFiles('**/Cargo.lock')"),
        ExprError::Function { .. }
    ));
    assert!(matches!(
        eval_err("format('{0} {1}', 'a')"),
        ExprError::Function { .. }
    ));
    assert!(matches!(
        eval_err("format('{x}')"),
        ExprError::Function { .. }
    ));
}

#[test]
fn hash_files_uses_the_host() {
    let contexts = contexts();
    let hasher = |patterns: &[String]| -> Result<String, String> {
        Ok(format!("hash:{}", patterns.join("|")))
    };
    let env = EvalEnv {
        contexts: &contexts,
        status: JobStatus::Success,
        hash_files: Some(&hasher),
    };
    let expr =
        parse_expression("hashFiles('**/Cargo.lock', 'rust-toolchain.toml')").expect("parse");
    assert_eq!(
        evaluate(&expr, &env).expect("eval"),
        ExprValue::string("hash:**/Cargo.lock|rust-toolchain.toml")
    );
}

#[test]
fn syntax_errors_have_columns() {
    let column = |source: &str| match parse_expression(source) {
        Err(ExprError::Syntax { column, .. }) => column,
        other => panic!("{source}: expected a syntax error, got {other:?}"),
    };
    assert_eq!(column("github.ref ="), 12);
    assert_eq!(column("'open"), 1);
    assert_eq!(column("matrix.os )"), 11);
    assert_eq!(column("contains(a, b"), 14);
    assert_eq!(column("github."), 8);
    assert_eq!(column(""), 1);
    assert!(parse_expression(&format!("{}1{}", "(".repeat(200), ")".repeat(200))).is_err());
    assert!(parse_expression(&format!("{}true", "!".repeat(200))).is_err());
}

#[test]
fn templates() {
    assert_eq!(
        split_template("a ${{ x }} b ${{ 'c}}' }}").expect("split"),
        vec![
            Segment::Text("a ".to_owned()),
            Segment::Expr("x".to_owned()),
            Segment::Text(" b ".to_owned()),
            Segment::Expr("'c}}'".to_owned()),
        ]
    );
    assert_eq!(
        split_template("${{ open").expect_err("open"),
        ExprError::UnterminatedTemplate
    );

    let contexts = contexts();
    let env = EvalEnv::new(&contexts);
    assert_eq!(
        render("wheel-${{ matrix.os }}-${{ matrix.python-version }}", &env).expect("render"),
        "wheel-ubuntu-latest-3.13"
    );
    assert_eq!(
        render("retries=${{ env.RETRIES == 3 }}", &env).expect("render"),
        "retries=true"
    );
    assert_eq!(
        render("no expressions", &env).expect("render"),
        "no expressions"
    );
    assert_eq!(
        evaluate_value("  ${{ fromJSON(needs.setup.outputs.matrix) }}  ", &env).expect("value"),
        ExprValue::from(json!({ "include": [{ "n": 1 }, { "n": 2 }] }))
    );
    assert_eq!(
        evaluate_value("v${{ 1 }}", &env).expect("value"),
        ExprValue::string("v1")
    );
}

#[test]
fn conditions() {
    let contexts = contexts();
    let ok = EvalEnv::new(&contexts);
    let failed = EvalEnv {
        status: JobStatus::Failure,
        ..ok
    };
    let cancelled = EvalEnv {
        status: JobStatus::Cancelled,
        ..ok
    };

    assert!(evaluate_condition(None, &ok).expect("no condition"));
    assert!(!evaluate_condition(None, &failed).expect("no condition after failure"));
    assert!(evaluate_condition(Some("github.event_name == 'push'"), &ok).expect("bare"));
    assert!(evaluate_condition(Some("${{ github.event_name == 'push' }}"), &ok).expect("wrapped"));
    // Sin función de estado lleva `success() &&` delante.
    assert!(
        !evaluate_condition(Some("github.event_name == 'push'"), &failed)
            .expect("implicit success")
    );
    assert!(evaluate_condition(Some("failure()"), &failed).expect("failure"));
    assert!(evaluate_condition(Some("always()"), &cancelled).expect("always"));
    assert!(evaluate_condition(Some("${{ cancelled() }}"), &cancelled).expect("cancelled"));
    assert!(!evaluate_condition(Some("success()"), &cancelled).expect("success when cancelled"));
    assert!(
        evaluate_condition(Some("failure() && contains(matrix.os, 'ubuntu')"), &failed)
            .expect("mixed")
    );
    // La trampa conocida de Actions: texto mezclado con `${{ }}` es una cadena no vacía.
    assert!(evaluate_condition(Some("${{ false }} && false"), &ok).expect("string condition"));
    assert!(evaluate_condition(Some("bogus("), &ok).is_err());
}
