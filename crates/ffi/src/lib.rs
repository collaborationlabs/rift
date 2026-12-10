use rift::{CopyMode, Create, CreateOptions, Created, Error, HookMode, Manager, RemoveOptions};
use serde::{Deserialize, Serialize};
use std::ffi::{CStr, CString, c_char};
use std::path::PathBuf;

#[derive(Deserialize)]
struct Request {
    database: Option<PathBuf>,
    #[serde(flatten)]
    command: Command,
}

#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
enum Command {
    Init {
        at: PathBuf,
    },
    Create {
        from: PathBuf,
        name: Option<String>,
        into: Option<PathBuf>,
        #[serde(rename = "copyAll")]
        copy_all: Option<bool>,
        hooks: Option<bool>,
        exclude: Option<Vec<String>>,
        include: Option<Vec<String>>,
        git: Option<bool>,
        #[serde(rename = "nestedGit")]
        nested_git: Option<bool>,
        #[serde(rename = "defaultExcludes")]
        default_excludes: Option<bool>,
        // answer with what the copy could not carry over, beside the path
        report: Option<bool>,
    },
    Remove {
        at: PathBuf,
        all: Option<bool>,
        hooks: Option<bool>,
    },
    List {
        of: PathBuf,
    },
    Ancestors {
        of: PathBuf,
    },
    Gc,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Value {
    Empty(()),
    Path(Option<PathBuf>),
    Paths(Vec<PathBuf>),
    Created(CreatedValue),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreatedValue {
    path: PathBuf,
    owners_not_kept: usize,
    attributes_not_kept: usize,
    special_files_left_out: usize,
    // as text: a name that is not UTF-8 (possible on Linux) is sent with its bad bytes replaced,
    // rather than failing the answer after the rift was made
    unreadable_left_out: Vec<String>,
}

impl From<Created> for CreatedValue {
    fn from(created: Created) -> Self {
        Self {
            path: created.path,
            owners_not_kept: created.report.owners_not_kept,
            attributes_not_kept: created.report.attributes_not_kept,
            special_files_left_out: created.report.special_files_left_out,
            unreadable_left_out: created
                .report
                .unreadable_left_out
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Response {
    Ok { value: Value },
    Error { error: Failure },
}

#[derive(Serialize)]
struct Failure {
    code: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<PathBuf>,
}

impl Failure {
    fn protocol(code: &'static str, message: String) -> Self {
        Self {
            code,
            message,
            path: None,
        }
    }
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        let (code, path) = match &error {
            Error::Io(_) => ("io", None),
            Error::Fs { path, .. } => ("io", Some(path.clone())),
            Error::Database(_) => ("database", None),
            Error::Walk(_) => ("walk", None),
            Error::Path(_) => ("invalid_path", None),
            Error::CowUnavailable(_) => ("cow_unavailable", None),
            Error::InitializationRequired(path) => ("initialization_required", Some(path.clone())),
            Error::WorkspaceNotInitialized(path) => {
                ("workspace_not_initialized", Some(path.clone()))
            }
            Error::MissingMarker(path) => ("missing_marker", Some(path.clone())),
            Error::UnsupportedEntry(path) => ("unsupported_entry", Some(path.clone())),
            Error::UnsafeGit(_) => ("unsafe_git", None),
            Error::NotManaged(path) => ("not_managed", Some(path.clone())),
            Error::MarkerMismatch(path) => ("marker_mismatch", Some(path.clone())),
            Error::UnknownMarker(path) => ("unknown_marker", Some(path.clone())),
            Error::AlreadyExists(path) => ("already_exists", Some(path.clone())),
            Error::MissingRift(path) => ("missing_rift", Some(path.clone())),
            Error::InsideSource(path) => ("inside_source", Some(path.clone())),
            Error::InvalidConfig { path, .. } => ("invalid_config", Some(path.clone())),
            Error::InvalidFilter(_) => ("invalid_filter", None),
            Error::InvalidOptions(_) => ("invalid_options", None),
            Error::LinkedWorktreeRequiresNoGit(path) => {
                ("linked_worktree_requires_no_git", Some(path.clone()))
            }
            Error::HookFailed { path, .. } => ("hook_failed", Some(path.clone())),
        };
        Self {
            code,
            message: error.to_string(),
            path,
        }
    }
}

fn execute(input: &str) -> Result<Value, Failure> {
    let request: Request = serde_json::from_str(input)
        .map_err(|error| Failure::protocol("invalid_request", error.to_string()))?;
    let mut manager = request
        .database
        .map_or_else(Manager::open_default, Manager::open)
        .map_err(Failure::from)?;
    match request.command {
        Command::Init { at } => manager
            .init(at)
            .map(|_| Value::Empty(()))
            .map_err(Failure::from),
        Command::Create {
            from,
            name,
            into,
            copy_all,
            hooks,
            exclude,
            include,
            git,
            nested_git,
            default_excludes,
            report,
        } => manager
            .create_reporting(
                Create::new(from).with_name(name).with_storage(into),
                CreateOptions::default()
                    .copy_mode(if copy_all.unwrap_or(false) {
                        CopyMode::All
                    } else {
                        CopyMode::Filtered
                    })
                    .hook_mode(if hooks.unwrap_or(true) {
                        HookMode::Run
                    } else {
                        HookMode::Skip
                    })
                    .exclude(exclude.unwrap_or_default())
                    .include(include.unwrap_or_default())
                    .git(git.unwrap_or(true))
                    .nested_git(nested_git.unwrap_or(true))
                    .default_excludes(default_excludes.unwrap_or(true)),
            )
            .map(|created| {
                if report.unwrap_or(false) {
                    Value::Created(created.into())
                } else {
                    Value::Path(Some(created.path))
                }
            })
            .map_err(Failure::from),
        Command::Remove { at, all, hooks } => {
            let options = RemoveOptions::default().hook_mode(if hooks.unwrap_or(true) {
                HookMode::Run
            } else {
                HookMode::Skip
            });
            if all.unwrap_or(false) {
                manager
                    .remove_all_with_options(at, options)
                    .map(Value::Paths)
                    .map_err(Failure::from)
            } else {
                manager
                    .remove_with_options(at, options)
                    .map(|()| Value::Empty(()))
                    .map_err(Failure::from)
            }
        }
        Command::List { of } => manager.list(of).map(Value::Paths).map_err(Failure::from),
        Command::Ancestors { of } => manager
            .ancestors(of)
            .map(Value::Paths)
            .map_err(Failure::from),
        Command::Gc => manager.gc().map(Value::Paths).map_err(Failure::from),
    }
}

unsafe fn response(input: *const c_char) -> Response {
    if input.is_null() {
        return Response::Error {
            error: Failure::protocol(
                "invalid_request",
                "rift_ffi_call received a null request".into(),
            ),
        };
    }
    // SAFETY: null was checked above. The caller promises any non-null input
    // points to a valid null-terminated request buffer for this call.
    let input = unsafe { CStr::from_ptr(input) };
    match input.to_str() {
        Ok(input) => match execute(input) {
            Ok(value) => Response::Ok { value },
            Err(error) => Response::Error { error },
        },
        Err(error) => Response::Error {
            error: Failure::protocol("invalid_request", error.to_string()),
        },
    }
}

/// # Safety
///
/// If `input` is non-null, it must point to a valid null-terminated byte
/// buffer for the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rift_ffi_call(input: *const c_char) -> *mut c_char {
    let response = std::panic::catch_unwind(|| {
        // SAFETY: forwarded from `rift_ffi_call`'s caller contract.
        unsafe { response(input) }
    })
    .unwrap_or_else(|_| Response::Error {
        error: Failure::protocol("panic", "rift FFI call panicked".into()),
    });
    let output = serde_json::to_string(&response).unwrap_or_else(|_| {
        r#"{"status":"error","error":{"code":"serialization","message":"failed to serialize response"}}"#
            .to_owned()
    });
    response_string_into_raw(output)
}

fn response_string_into_raw(output: String) -> *mut c_char {
    match CString::new(output) {
        Ok(output) => output.into_raw(),
        Err(_) => c"{\"status\":\"error\",\"error\":{\"code\":\"serialization\",\"message\":\"response contained an interior null byte\"}}"
            .to_owned()
            .into_raw(),
    }
}

/// # Safety
///
/// `output` must be a pointer previously returned by `rift_ffi_call` that has
/// not already been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rift_ffi_free(output: *mut c_char) {
    if !output.is_null() {
        // SAFETY: the caller promises `output` came from `CString::into_raw`
        // in `rift_ffi_call`, and this function takes back ownership once.
        unsafe {
            drop(CString::from_raw(output));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_errors_are_exposed_with_codes_and_data() {
        let response = Response::Error {
            error: Error::WorkspaceNotInitialized(PathBuf::from("/tmp/app")).into(),
        };
        let response = serde_json::to_value(response).unwrap();

        assert_eq!(response["status"], "error");
        assert_eq!(response["error"]["code"], "workspace_not_initialized");
        assert_eq!(
            response["error"]["message"],
            "workspace is not initialized: /tmp/app"
        );
        assert_eq!(response["error"]["path"], "/tmp/app");
    }

    #[test]
    fn new_create_options_are_accepted_by_the_protocol() {
        let request = serde_json::from_str::<Request>(
            r#"{
                "command": "create",
                "from": "/tmp/app",
                "name": "child",
                "into": null,
                "copyAll": true,
                "hooks": false
            }"#,
        )
        .unwrap();

        assert!(matches!(
            request.command,
            Command::Create {
                copy_all: Some(true),
                hooks: Some(false),
                ..
            }
        ));
    }

    #[test]
    fn exclude_and_include_are_accepted_by_the_protocol() {
        let request = serde_json::from_str::<Request>(
            r#"{
                "command": "create",
                "from": "/tmp/app",
                "exclude": ["fixtures", "**/build/cache"],
                "include": ["dist"]
            }"#,
        )
        .unwrap();

        let Command::Create {
            exclude, include, ..
        } = request.command
        else {
            panic!("expected a create command");
        };
        assert_eq!(exclude.unwrap(), vec!["fixtures", "**/build/cache"]);
        assert_eq!(include.unwrap(), vec!["dist"]);
    }

    #[test]
    fn null_exclude_and_include_are_accepted_like_other_optional_fields() {
        let request = serde_json::from_str::<Request>(
            r#"{"command": "create", "from": "/tmp/app", "exclude": null, "include": null}"#,
        )
        .unwrap();

        assert!(matches!(
            request.command,
            Command::Create {
                exclude: None,
                include: None,
                ..
            }
        ));
    }

    #[test]
    fn invalid_options_error_is_exposed_with_a_code() {
        let response = serde_json::to_value(Response::Error {
            error: Error::InvalidOptions("cannot combine".into()).into(),
        })
        .unwrap();

        assert_eq!(response["error"]["code"], "invalid_options");
    }

    #[test]
    fn invalid_filter_error_is_exposed_with_a_code() {
        let response = serde_json::to_value(Response::Error {
            error: Error::InvalidFilter("dangling '\\'".into()).into(),
        })
        .unwrap();

        assert_eq!(response["error"]["code"], "invalid_filter");
    }

    #[test]
    fn nested_git_is_accepted_by_the_protocol() {
        let request = serde_json::from_str::<Request>(
            r#"{"command": "create", "from": "/tmp/app", "nestedGit": false}"#,
        )
        .unwrap();
        assert!(matches!(
            request.command,
            Command::Create {
                nested_git: Some(false),
                ..
            }
        ));
    }

    #[test]
    fn git_is_accepted_by_the_protocol_and_its_error_has_a_code() {
        let request = serde_json::from_str::<Request>(
            r#"{"command": "create", "from": "/tmp/app", "git": false}"#,
        )
        .unwrap();
        assert!(matches!(
            request.command,
            Command::Create {
                git: Some(false),
                ..
            }
        ));

        let request =
            serde_json::from_str::<Request>(r#"{"command": "create", "from": "/tmp/app"}"#)
                .unwrap();
        assert!(matches!(request.command, Command::Create { git: None, .. }));

        let response = serde_json::to_value(Response::Error {
            error: Error::LinkedWorktreeRequiresNoGit(PathBuf::from("/tmp/wt")).into(),
        })
        .unwrap();
        assert_eq!(response["error"]["code"], "linked_worktree_requires_no_git");
        assert_eq!(response["error"]["path"], "/tmp/wt");
    }

    #[test]
    fn default_excludes_is_accepted_by_the_protocol() {
        let request = serde_json::from_str::<Request>(
            r#"{"command": "create", "from": "/tmp/app", "defaultExcludes": false}"#,
        )
        .unwrap();

        assert!(matches!(
            request.command,
            Command::Create {
                default_excludes: Some(false),
                ..
            }
        ));

        let request = serde_json::from_str::<Request>(
            r#"{"command": "create", "from": "/tmp/app", "defaultExcludes": null}"#,
        )
        .unwrap();

        assert!(matches!(
            request.command,
            Command::Create {
                default_excludes: None,
                ..
            }
        ));
    }

    #[test]
    fn remove_hooks_option_is_accepted_by_the_protocol() {
        let request = serde_json::from_str::<Request>(
            r#"{
                "command": "remove",
                "at": "/tmp/app",
                "all": true,
                "hooks": false
            }"#,
        )
        .unwrap();

        assert!(matches!(
            request.command,
            Command::Remove {
                all: Some(true),
                hooks: Some(false),
                ..
            }
        ));
    }

    #[test]
    fn hook_and_config_errors_are_exposed_with_codes_and_paths() {
        let config = serde_json::to_value(Response::Error {
            error: Error::InvalidConfig {
                path: PathBuf::from("/tmp/app/.rift.toml"),
                message: "bad".into(),
            }
            .into(),
        })
        .unwrap();
        let hook = serde_json::to_value(Response::Error {
            error: Error::HookFailed {
                hook: "postcreate".into(),
                path: PathBuf::from("/tmp/app"),
                command: "exit 1".into(),
                message: "exited with 1".into(),
            }
            .into(),
        })
        .unwrap();

        assert_eq!(config["error"]["code"], "invalid_config");
        assert_eq!(config["error"]["path"], "/tmp/app/.rift.toml");
        assert_eq!(hook["error"]["code"], "hook_failed");
        assert_eq!(hook["error"]["path"], "/tmp/app");
    }

    #[test]
    fn a_file_error_is_exposed_as_io_with_the_entry_it_was_copying() {
        let response = serde_json::to_value(Response::Error {
            error: Error::Fs {
                operation: "copying the owner of",
                path: PathBuf::from("/tmp/app/.viminfo"),
                source: std::io::Error::from_raw_os_error(1),
            }
            .into(),
        })
        .unwrap();

        assert_eq!(response["error"]["code"], "io");
        assert_eq!(response["error"]["path"], "/tmp/app/.viminfo");
        assert_eq!(
            response["error"]["message"],
            format!(
                "copying the owner of /tmp/app/.viminfo: {}",
                std::io::Error::from_raw_os_error(1)
            )
        );
    }

    #[test]
    fn a_created_rift_is_answered_with_its_report_when_asked() {
        let request = serde_json::from_str::<Request>(
            r#"{"command": "create", "from": "/tmp/app", "report": true}"#,
        )
        .unwrap();
        assert!(matches!(
            request.command,
            Command::Create {
                report: Some(true),
                ..
            }
        ));

        let response = serde_json::to_value(Response::Ok {
            value: Value::Created(CreatedValue {
                path: PathBuf::from("/tmp/child"),
                owners_not_kept: 2,
                attributes_not_kept: 1,
                special_files_left_out: 3,
                unreadable_left_out: vec!["secret.key".to_owned(), "locked".to_owned()],
            }),
        })
        .unwrap();
        assert_eq!(
            response["value"],
            serde_json::json!({
                "path": "/tmp/child",
                "ownersNotKept": 2,
                "attributesNotKept": 1,
                "specialFilesLeftOut": 3,
                "unreadableLeftOut": ["secret.key", "locked"]
            })
        );
    }

    #[test]
    fn ffi_response_allocation_handles_interior_nulls() {
        let output = response_string_into_raw("bad\0json".into());
        // SAFETY: `response_string_into_raw` returns a valid C string pointer
        // that remains allocated until `rift_ffi_free` takes it back below.
        let response = unsafe { CStr::from_ptr(output).to_string_lossy().into_owned() };

        assert!(response.contains("interior null byte"));

        // SAFETY: `output` came from `response_string_into_raw` and has not
        // been freed yet.
        unsafe {
            rift_ffi_free(output);
        }
    }
}
