//! The desktop shell of Git Workbench.
//!
//! It owns the process and its windows: where the profile lives, which windows exist and what
//! they may load, the single command through which a window reaches the backend, the events that
//! go back to exactly one window, and how the application starts, hands over a second launch and
//! quits. Everything about repositories is the core crate's; the two meet in `connect.rs`.

use std::ffi::OsString;
use std::sync::{Arc, Mutex};

use git_workbench_core::ipc::Router;
use git_workbench_core::shell::SharedShell;
use tauri::{Manager, RunEvent};

mod app;
mod arguments;
pub mod backend;
mod channels;
pub mod connect;
#[cfg(feature = "e2e")]
mod e2e;
pub mod helper;
mod ipc;
mod menu;
mod platform;
mod profile;
mod registry;
mod security;
pub mod services;
mod shell;
mod window_state;
mod windows;
mod zoom;

use app::{lock, log_failure, ShellApp, ShellParts};
use backend::ShellBackend;
use connect::BackendSeam;
use ipc::IpcState;
use profile::{Platform, Profile};
use registry::WindowRegistry;
use shell::DesktopShell;

/// Launches that arrived from other instances before this one was ready for them.
const MAX_WAITING_LAUNCHES: usize = 20;

/// Where a second launch is handed to: the running shell, or a short queue until it exists.
#[derive(Default)]
struct Handoff {
    shell: Option<Arc<ShellApp>>,
    waiting: Vec<(Vec<String>, String)>,
}

fn second_launch(handoff: &Mutex<Handoff>, argv: Vec<String>, cwd: String) {
    let shell = {
        let mut handoff = lock(handoff);
        match handoff.shell.clone() {
            Some(shell) => shell,
            None => {
                if handoff.waiting.len() < MAX_WAITING_LAUNCHES {
                    handoff.waiting.push((argv, cwd));
                }
                return;
            }
        }
    };
    shell.second_instance(&argv, &cwd);
}

fn shell_of(app: &tauri::AppHandle) -> Option<Arc<ShellApp>> {
    app.try_state::<Arc<ShellApp>>().map(|shell| Arc::clone(shell.inner()))
}

fn startup_failed(error: &dyn std::fmt::Display) -> ! {
    log_failure("Application startup failed", error);
    std::process::exit(1);
}

/// Runs the application with the backend `connect.rs` connects.
pub fn run() {
    run_with(connect::connect_backend);
}

/// Runs the application with the backend `connect` returns. [`run`] is this with the real
/// connection; a harness can pass a scripted backend to exercise the shell alone.
pub fn run_with<C>(connect: C)
where
    C: FnOnce(BackendSeam<'_>) -> Arc<dyn ShellBackend> + Send + 'static,
{
    // Before anything that could start a thread or a web process.
    security::enforce_web_process_sandbox();
    #[cfg(feature = "e2e")]
    e2e::announce();
    let argv: Vec<OsString> = std::env::args_os().collect();
    let cwd = std::env::current_dir().unwrap_or_default();
    let options = arguments::launch_options(&argv, &cwd);
    let Some(profile) = Profile::resolve(options.user_data_dir.as_deref(), &cwd, Platform::current(), |name| {
        std::env::var_os(name)
    }) else {
        startup_failed(&"the profile directory could not be determined");
    };
    let launch_paths = arguments::own_repository_paths(&argv, &cwd);

    let mut context = tauri::generate_context!();
    // One running instance per profile: a second launch on the same profile hands over its
    // repositories, while another profile (a test run, for one) is an instance of its own.
    let identifier = profile.instance_identifier(&context.config().identifier);
    context.config_mut().identifier = identifier;

    let handoff = Arc::new(Mutex::new(Handoff::default()));
    let from_second_launch = Arc::clone(&handoff);
    let builder = tauri::Builder::default()
        // First, so that a second launch ends before it creates anything.
        .plugin(tauri_plugin_single_instance::init(move |_app, argv, cwd| {
            second_launch(&from_second_launch, argv, cwd);
        }))
        // Native dialogs, used from Rust only. The capability file grants the renderer none of
        // this plugin's commands.
        .plugin(tauri_plugin_dialog::init())
        .enable_macos_default_menu(false)
        .invoke_handler(tauri::generate_handler![ipc::ipc])
        .setup(move |app| {
            let handle = app.handle().clone();
            let development_url = if tauri::is_dev() {
                app.config().build.dev_url.clone()
            } else {
                None
            };
            let application_url = security::application_url(development_url.as_ref(), Platform::current());
            let registry = Arc::new(WindowRegistry::new());
            let desktop = Arc::new(DesktopShell::new(handle.clone(), Arc::clone(&registry)));
            // Failures the user is not shown go to standard error. The detail can name paths and
            // remotes, so a release build logs the channel alone, as the Electron shell did.
            let detailed = tauri::is_dev();
            let mut router = Router::new()
                .with_failure_log(Arc::new(move |channel, error| {
                    if detailed {
                        log_failure(&format!("IPC handler failed: {channel}"), error);
                    } else {
                        eprintln!("IPC handler failed: {channel}");
                    }
                }))
                .with_contract_samples();
            let backend = {
                let runtime = tauri::async_runtime::handle();
                let _context = runtime.inner().enter();
                connect(BackendSeam {
                    profile_directory: profile.directory(),
                    shell: Arc::clone(&desktop) as SharedShell,
                    router: &mut router,
                })
            };
            let shell = ShellApp::new(ShellParts {
                app: handle,
                profile,
                application_url,
                log_console: options.log_console,
                backend,
                registry,
                desktop,
                launch_paths,
            });
            channels::register(&mut router, &shell);
            app.manage(Arc::new(IpcState {
                shell: Arc::clone(&shell),
                router,
            }));
            app.manage(Arc::clone(&shell));
            #[cfg(feature = "e2e")]
            e2e::start(&shell);

            let waiting = {
                let mut handoff = lock(&handoff);
                handoff.shell = Some(Arc::clone(&shell));
                std::mem::take(&mut handoff.waiting)
            };
            for (argv, cwd) in waiting {
                shell.second_instance(&argv, &cwd);
            }

            tauri::async_runtime::spawn(async move {
                if let Err(error) = shell.ensure_main_window().await {
                    log_failure("Application startup failed", &error);
                    shell.app.exit(1);
                }
            });
            Ok(())
        });
    #[cfg(target_os = "macos")]
    let builder = builder
        .menu(|app| menu::build(app, tauri::is_dev()))
        .on_menu_event(|app, event| {
            if let Some(shell) = shell_of(app) {
                menu::activated(&shell, event.id().as_ref());
            }
        })
        .on_web_content_process_terminate(|webview| {
            let Some(shell) = shell_of(webview.app_handle()) else {
                return;
            };
            if let Some(caller) = shell.registry.caller_for_label(webview.label()) {
                shell.renderer_crashed(caller.owner_id);
            }
        });

    let app = match builder.build(context) {
        Ok(app) => app,
        Err(error) => startup_failed(&error),
    };
    app.run(|app, event| match event {
        RunEvent::ExitRequested { code, api, .. } => {
            if let Some(shell) = shell_of(app) {
                if !shell.allow_exit(code) {
                    api.prevent_exit();
                }
            }
        }
        RunEvent::Exit => {
            if let Some(shell) = shell_of(app) {
                shell.exiting();
            }
        }
        // Finder and the Dock ask through events, not through the command line.
        #[cfg(target_os = "macos")]
        RunEvent::Opened { urls } => {
            if let Some(shell) = shell_of(app) {
                let paths = urls.iter().filter_map(|url| url.to_file_path().ok()).collect();
                shell.open_requested_paths(paths);
                shell.focus_main_window();
            }
        }
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => {
            if let Some(shell) = shell_of(app) {
                shell.activate();
            }
        }
        _ => {}
    });
}
