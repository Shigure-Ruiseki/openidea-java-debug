use openidea_plugin::{Error, Invocation, Plugin, register_plugin};
use serde_json::{Map, Value, json};

const DEFAULT_JAVA: &str = "java";
const DEFAULT_WRAPPER_JAR: &str = "gradle/wrapper/gradle-wrapper.jar";
const GRADLE_WRAPPER_MAIN: &str = "org.gradle.wrapper.GradleWrapperMain";

#[derive(Default)]
struct JavaDebug;

impl Plugin for JavaDebug {
    fn run_command(
        &mut self,
        id: &str,
        _ctx: &Invocation,
        arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        match id {
            "prepare" => prepare_run_config(arg).map(Some),
            other => Err(Error::NotFound(format!("unknown command: {other}"))),
        }
    }
}

register_plugin!(JavaDebug);

fn prepare_run_config(raw: Option<&str>) -> Result<String, Error> {
    let raw = raw
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| Error::Invalid("Run Configuration snapshot is missing".into()))?;

    let snapshot: Value = serde_json::from_str(raw)
        .map_err(|error| Error::Invalid(format!("invalid Run Configuration snapshot: {error}")))?;

    let params = snapshot.get("params").and_then(Value::as_object);

    let project_root = snapshot
        .get("projectRoot")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Error::Invalid("Open a project before launching Gradle".into()))?;

    let cwd = get_param(params, "workingDirectory")
        .or_else(|| {
            snapshot
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or(project_root);

    let java = get_param(params, "javaExecutable").unwrap_or(DEFAULT_JAVA);

    let wrapper_jar = get_param(params, "wrapperJar").unwrap_or(DEFAULT_WRAPPER_JAR);

    validate_project_relative_path(wrapper_jar)?;

    let tasks_text = get_param(params, "tasks")
        .or_else(|| get_param(params, "task"))
        .ok_or_else(|| Error::Invalid("At least one Gradle task is required".into()))?;

    let tasks = split_command_line(tasks_text)?;

    if tasks.is_empty() {
        return Err(Error::Invalid(
            "At least one Gradle task is required".into(),
        ));
    }

    if tasks.iter().any(|task| task.starts_with('-')) {
        return Err(Error::Invalid(
            "The Tasks field accepts task names only; put options in Gradle arguments".into(),
        ));
    }

    let jvm_args = split_command_line(get_param(params, "gradleJvmArgs").unwrap_or(""))?;

    let mut gradle_args = split_command_line(get_param(params, "gradleArgs").unwrap_or(""))?;

    // The launch mode is authoritative. Existing environment variables or saved
    // arguments must never turn an ordinary Run into a debugger attachment.
    let is_debug = get_mode(&snapshot, params) == "debug";

    if is_debug {
        push_unique(&mut gradle_args, "--debug-jvm");
    }

    let mut args = jvm_args;
    args.extend([
        "-classpath".to_owned(),
        wrapper_jar.to_owned(),
        GRADLE_WRAPPER_MAIN.to_owned(),
    ]);
    args.extend(tasks);
    args.extend(gradle_args);

    // Preserve the environment already present on the Run Configuration (including
    // values supplied by OpenIDEA), then let the plugin UI override/add its entries.
    let mut env = snapshot
        .get("env")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // Unlike scalar parameters, environmentVariables is a multiline KEY=VALUE
    // document. Do not trim the whole string: trailing spaces in the final value
    // are significant and must survive the UI -> launch-config round trip.
    env.extend(parse_env_vars(
        get_param_raw(params, "environmentVariables").unwrap_or("")
    )?);

    // API 1.21 treats `javaDebug` as an instruction for the host to attach to a
    // loopback JDWP listener. Omitting `port` enables its listener-output flow:
    // OpenIDEA extracts the actual port from the forked JVM's JDWP banner, so
    // custom Gradle JavaExec debugOptions ports work without guessing 5005.
    // Explicit null clears stale metadata for ordinary Run launches.
    let java_debug = if is_debug {
        json!({ "host": "127.0.0.1" })
    } else {
        Value::Null
    };

    let patch = json!({
        "command": java,
        "args": args,
        "cwd": cwd,
        "env": env,
        "javaDebug": java_debug,
    });

    serde_json::to_string(&patch).map_err(|error| {
        Error::Failed(format!("could not serialize launch configuration: {error}"))
    })
}

fn get_mode(snapshot: &Value, params: Option<&Map<String, Value>>) -> String {
    let mode = snapshot
        .get("mode")
        .and_then(Value::as_str)
        .or_else(|| get_param(params, "mode"))
        .unwrap_or("run");

    match mode.trim().to_ascii_lowercase().as_str() {
        "debug" => "debug".to_owned(),
        _ => "run".to_owned(),
    }
}

fn get_param<'a>(params: Option<&'a Map<String, Value>>, key: &str) -> Option<&'a str> {
    params
        .and_then(|map| map.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Returns a non-empty string parameter without changing its contents.
fn get_param_raw<'a>(params: Option<&'a Map<String, Value>>, key: &str) -> Option<&'a str> {
    params
        .and_then(|map| map.get(key))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
}

fn push_unique(args: &mut Vec<String>, value: &str) {
    if !args.iter().any(|arg| arg == value) {
        args.push(value.to_owned());
    }
}

/// Parses KEY=VALUE lines. Values may contain '='.
/// Empty values are allowed; empty keys are not.
fn parse_env_vars(input: &str) -> Result<Map<String, Value>, Error> {
    let mut env = Map::new();

    for (index, line) in input.lines().enumerate() {
        // Trim only for blank/comment detection. The value portion is opaque:
        // whitespace after '=' (including trailing whitespace) belongs to VALUE.
        let trimmed = line.trim();

        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let (key, value) = line.split_once('=').ok_or_else(|| {
            Error::Invalid(format!(
                "Invalid environment variable on line {}: expected KEY=VALUE",
                index + 1
            ))
        })?;

        let key = key.trim();

        if key.is_empty() || key.contains('\0') || key.contains('=') {
            return Err(Error::Invalid(format!(
                "Invalid environment variable name on line {}",
                index + 1
            )));
        }

        if value.contains('\0') {
            return Err(Error::Invalid(format!(
                "Environment variable value on line {} contains a NUL character",
                index + 1
            )));
        }

        env.insert(key.to_owned(), Value::String(value.to_owned()));
    }

    Ok(env)
}

/// Splits a command-line field while preserving quoted groups as one argument.
fn split_command_line(input: &str) -> Result<Vec<String>, Error> {
    let mut output = Vec::new();
    let mut token = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    let mut started = false;

    while let Some(ch) = chars.next() {
        match ch {
            '\'' | '"' if quote == Some(ch) => {
                quote = None;
                started = true;
            }
            '\'' | '"' if quote.is_none() => {
                quote = Some(ch);
                started = true;
            }
            '\\' => {
                if let Some(next) = chars.peek().copied() {
                    let should_escape = next.is_whitespace() || next == '\\' || quote == Some(next);

                    if should_escape {
                        token.push(chars.next().expect("peeked character"));
                    } else {
                        token.push('\\');
                    }
                } else {
                    token.push('\\');
                }

                started = true;
            }
            ch if ch.is_whitespace() && quote.is_none() => {
                if started {
                    output.push(std::mem::take(&mut token));
                    started = false;
                }
            }
            other => {
                token.push(other);
                started = true;
            }
        }
    }

    if quote.is_some() {
        return Err(Error::Invalid(
            "Unclosed quote in command-line arguments".into(),
        ));
    }

    if started {
        output.push(token);
    }

    Ok(output)
}

/// Wrapper JAR must be relative and must not escape the project directory.
fn validate_project_relative_path(path: &str) -> Result<(), Error> {
    let normalized = path.replace('\\', "/");
    let has_drive_prefix = normalized.as_bytes().get(1) == Some(&b':');

    if normalized.is_empty()
        || normalized.starts_with('/')
        || has_drive_prefix
        || normalized.split('/').any(|part| part == "..")
        || normalized.contains('\0')
    {
        return Err(Error::Invalid(
            "Gradle Wrapper JAR must be a project-relative path without '..' segments".into(),
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parser_keeps_quoted_values_together() {
        assert_eq!(
            split_command_line(r#"-Dfoo="some value" --stacktrace"#).unwrap(),
            vec!["-Dfoo=some value", "--stacktrace"]
        );
    }

    #[test]
    fn parser_rejects_unclosed_quotes() {
        assert!(split_command_line(r#"-Dfoo="unfinished"#).is_err());
    }

    #[test]
    fn environment_parser_preserves_equals_in_values() {
        let env =
            parse_env_vars("JAVA_HOME=C:/Java/jdk\nTOKEN=abc=def\nEMPTY=\n# comment\n").unwrap();

        assert_eq!(env["JAVA_HOME"], "C:/Java/jdk");
        assert_eq!(env["TOKEN"], "abc=def");
        assert_eq!(env["EMPTY"], "");
    }

    #[test]
    fn environment_parser_preserves_leading_and_trailing_value_whitespace() {
        let env = parse_env_vars("  TOKEN=  keep these spaces  \nFINAL=trailing spaces  ").unwrap();

        assert_eq!(env["TOKEN"], "  keep these spaces  ");
        assert_eq!(env["FINAL"], "trailing spaces  ");
    }

    #[test]
    fn raw_environment_parameter_preserves_final_line_whitespace() {
        let snapshot = json!({
            "projectRoot": "/workspace/project",
            "params": {
                "tasks": "build",
                "environmentVariables": "TOKEN=value  "
            }
        });
        let patch: Value = serde_json::from_str(
            &prepare_run_config(Some(&snapshot.to_string())).unwrap()
        ).unwrap();

        assert_eq!(patch["env"]["TOKEN"], "value  ");
    }

    #[test]
    fn environment_parser_rejects_invalid_lines() {
        assert!(parse_env_vars("INVALID_LINE").is_err());
        assert!(parse_env_vars("=empty-key").is_err());
    }

    #[test]
    fn wrapper_path_cannot_escape_project_root() {
        assert!(validate_project_relative_path("gradle/wrapper/gradle-wrapper.jar").is_ok());

        assert!(validate_project_relative_path("../../outside.jar").is_err());
        assert!(validate_project_relative_path("C:/outside.jar").is_err());
    }

    #[test]
    fn hot_swap_flag_is_not_duplicated() {
        let mut args = split_command_line("--hotswap --stacktrace").unwrap();
        push_unique(&mut args, "--hotswap");

        assert_eq!(args.iter().filter(|arg| *arg == "--hotswap").count(), 1);
    }

    /// Exercise the same public SDK callback OpenIDEA invokes for `prepare`.
    fn prepare_through_sdk(mode: &str) -> Value {
        use openidea_plugin::mock::MockHost;

        let host = MockHost::install();
        let mut plugin = JavaDebug;
        let snapshot = json!({
            "projectRoot": "/workspace/project",
            "cwd": "/workspace/project",
            "mode": mode,
            "params": {
                "tasks": "runClient25",
                "gradleArgs": "--hotswap"
            }
        });
        let raw = snapshot.to_string();
        let output = plugin
            .run_command("prepare", &host.invocation(), Some(&raw))
            .unwrap()
            .expect("prepare must return a launch patch");

        serde_json::from_str(&output).expect("prepare must return valid JSON")
    }

    #[test]
    fn sdk_debug_preparation_returns_dynamic_java_debug_target() {
        let patch = prepare_through_sdk("debug");
        let args = patch["args"].as_array().expect("args must be an array");

        assert!(args.iter().any(|arg| arg == "--debug-jvm"));
        assert!(args.iter().any(|arg| arg == "--hotswap"));
        assert_eq!(patch["javaDebug"], json!({ "host": "127.0.0.1" }));
        assert!(patch["javaDebug"].get("port").is_none());
    }

    #[test]
    fn sdk_run_preparation_clears_java_debug_target() {
        let patch = prepare_through_sdk("run");
        let args = patch["args"].as_array().expect("args must be an array");

        assert!(!args.iter().any(|arg| arg == "--debug-jvm"));
        assert!(patch["javaDebug"].is_null());
    }

    #[test]
    fn run_mode_does_not_become_debug_from_inherited_jdwp_options() {
        let snapshot = json!({
            "projectRoot": "/workspace/project",
            "mode": "run",
            "env": {
                "JAVA_TOOL_OPTIONS": "-agentlib:jdwp=transport=dt_socket,server=y,suspend=n,address=*:5005"
            },
            "params": { "tasks": "runClient25" }
        });
        let patch: Value =
            serde_json::from_str(&prepare_run_config(Some(&snapshot.to_string())).unwrap()).unwrap();

        assert!(patch["javaDebug"].is_null());
        assert_eq!(
            patch["env"]["JAVA_TOOL_OPTIONS"],
            snapshot["env"]["JAVA_TOOL_OPTIONS"]
        );
    }
}
