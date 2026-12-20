#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// Language: en-GB
pub(crate) const APP_NAME: &str = "EncBy";
pub(crate) const APP_USER_AGENT: &str = concat!("EncBy/", env!("CARGO_PKG_VERSION"));
mod about;
mod accessibility;
mod accessibility_gui_test;
mod analysis_input;
mod app;
mod audio_output;
mod backend;
mod batch_resume;
mod bulk_io;
mod chapter_metadata;
mod comparison;
mod completion_sound;
mod cpu_budget;
mod dependency_installer;
mod diagnostics;
mod disc_tools;
mod dock_layout;
mod encoding_profiles;
mod estimate;
mod eta;
mod finish_estimate;
mod format_guide;
mod health;
mod health_ui;
mod hidden_cpu_gui_test;
mod instance;
mod media_engine;
mod media_gui_test;
mod media_tools_ui;
mod model;
mod onboarding;
mod open_actions;
mod output_folder_cleanup;
mod owned_process;
mod pixel_activity;
mod playback;
mod power;
mod preferences;
mod profile;
mod progress_ui;
mod queue_presentation;
mod queue_selection;
mod return_dispatch;
mod return_outputs;
mod return_outputs_ui;
mod run_progress;
mod settings_browser;
mod settings_guide;
mod setup;
mod setup_ui;
mod startup;
mod subtitle;
mod subtitle_editor_ui;
mod subtitle_providers;
mod subtitle_providers_ui;
mod theme_gui_test;
mod themes;
mod tray;
mod ui_help;
mod ui_table;
mod updates;
mod watch_folders;
mod watch_folders_ui;
mod windows_native;
mod work_progress;
mod workspace_cleanup;

fn main() -> eframe::Result {
    diagnostics::install_hook();
    if std::env::args().any(|argument| argument == "--return-outputs-self-test") {
        return match return_dispatch::self_test() {
            Ok(report) => {
                println!("{report}");
                Ok(())
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        };
    }
    if std::env::args().any(|argument| argument == "--batch-resume-self-test") {
        return match backend::saved_batch_self_test() {
            Ok(report) => {
                println!("{report}");
                Ok(())
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        };
    }
    if std::env::args().any(|argument| argument == "--hidden-cpu-gui-self-test") {
        return hidden_cpu_gui_test::run();
    }
    if std::env::args().any(|argument| argument == "--cpu-budget-worker") {
        return match cpu_budget::test_worker() {
            Ok(()) => Ok(()),
            Err(message) => {
                eprintln!("{message}");
                std::process::exit(1);
            }
        };
    }
    if std::env::args().any(|argument| argument == "--cpu-budget-self-test") {
        return match cpu_budget::self_test() {
            Ok(report) => {
                println!("{report}");
                Ok(())
            }
            Err(message) => {
                eprintln!("{message}");
                std::process::exit(1);
            }
        };
    }
    if std::env::args().any(|argument| argument == "--themes-gui-self-test") {
        return theme_gui_test::run();
    }
    if std::env::args().any(|argument| argument == "--accessibility-gui-self-test") {
        return accessibility_gui_test::run();
    }
    if std::env::args().any(|argument| argument == "--watch-folders-self-test") {
        return match watch_folders::self_test() {
            Ok(report) => {
                println!("{report}");
                Ok(())
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        };
    }
    if std::env::args_os().any(|argument| argument == "--watch-enqueue") {
        let arguments: Vec<_> = std::env::args_os().skip(1).collect();
        if arguments.len() != 4 || arguments[0] != "--watch-enqueue" || arguments[2] != "--path" {
            eprintln!("Expected a watched-folder profile identifier and a path argument.");
            std::process::exit(2);
        }
        let Some(profile) = arguments[1].to_str() else {
            eprintln!("The profile identifier is invalid.");
            std::process::exit(2);
        };
        return match watch_folders::enqueue_default(profile, std::path::Path::new(&arguments[3])) {
            Ok(()) => Ok(()),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        };
    }
    if std::env::args().any(|argument| argument == "--accessibility-self-test") {
        return match accessibility::self_test() {
            Ok(report) => {
                println!("{report}");
                Ok(())
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        };
    }
    if std::env::args().any(|argument| argument == "--media-gui-self-test") {
        return media_gui_test::run();
    }
    if std::env::args().any(|argument| argument == "--media-tools-self-test") {
        return match media_engine::self_test() {
            Ok(report) => {
                println!("{report}");
                Ok(())
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        };
    }
    if std::env::args().any(|argument| argument == "--tray-self-test") {
        return match tray::self_test() {
            Ok(checks) => {
                println!(
                    "{}",
                    serde_json::json!({"Language":"en-GB","Status":"Passed","Checks":checks})
                );
                Ok(())
            }
            Err(message) => {
                eprintln!("{message}");
                std::process::exit(1);
            }
        };
    }
    if std::env::args().any(|arg| arg == "--cleanup-workspace") {
        let work = std::env::var_os("VIDEO_COMPRESSION_CLEANUP_WORK_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_default();
        return match backend::cleanup_workspace(&work) {
            Ok(report) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
                Ok(())
            }
            Err(message) => {
                eprintln!("{message}");
                std::process::exit(1);
            }
        };
    }
    if std::env::args().any(|arg| arg == "--estimate-self-test") {
        return match estimate::self_test() {
            Ok(report) => {
                println!("{report}");
                Ok(())
            }
            Err(message) => {
                eprintln!("{message}");
                std::process::exit(1);
            }
        };
    }
    if std::env::args().any(|arg| arg == "--frame-repair-self-test") {
        return match health::frames::self_test() {
            Ok(report) => {
                println!("{report}");
                Ok(())
            }
            Err(message) => {
                eprintln!("{message}");
                std::process::exit(1);
            }
        };
    }
    if std::env::args().any(|arg| arg == "--health-self-test") {
        return match health::self_test() {
            Ok(report) => {
                println!("{report}");
                Ok(())
            }
            Err(message) => {
                eprintln!("{message}");
                std::process::exit(1);
            }
        };
    }
    if std::env::args().any(|arg| arg == "--self-test") {
        return match backend::self_test() {
            Ok(()) => Ok(()),
            Err(message) => {
                eprintln!("{message}");
                std::process::exit(1);
            }
        };
    }
    let gui_test = if std::env::args().any(|arg| arg == "--gui-sample-self-test") {
        match backend::prepare_gui_sample_test() {
            Ok(test) => Some(test),
            Err(message) => {
                eprintln!("{message}");
                std::process::exit(1);
            }
        }
    } else {
        None
    };
    let comparison_test =
        if std::env::args().any(|argument| argument == "--comparison-gui-self-test") {
            match backend::prepare_gui_comparison_test() {
                Ok(test) => Some(test),
                Err(message) => {
                    eprintln!("{message}");
                    std::process::exit(1);
                }
            }
        } else {
            None
        };
    let batch_test = if std::env::args().any(|argument| argument == "--batch-gui-self-test") {
        match backend::prepare_gui_sample_test() {
            Ok(test) => Some(test),
            Err(message) => {
                eprintln!("{message}");
                std::process::exit(1);
            }
        }
    } else {
        None
    };
    let instance_test =
        std::env::args().any(|argument| argument == "--single-instance-gui-self-test");
    let isolated = !instance_test
        && (std::env::var_os("VIDEO_COMPRESSION_SMOKE_JSON").is_some()
            || std::env::args().any(|argument| {
                matches!(
                    argument.as_str(),
                    "--tray-gui-self-test"
                        | "--gui-sample-self-test"
                        | "--batch-gui-self-test"
                        | "--comparison-gui-self-test"
                )
            }));
    let welcome = if isolated
        || instance_test
        || std::env::var_os("VIDEO_COMPRESSION_PREFERENCES_ROOT").is_some()
    {
        false
    } else {
        match profile::prepare() {
            Ok(welcome) => welcome,
            Err(error) => {
                rfd::MessageDialog::new().set_title("EncBy · Profile unavailable")
                    .set_level(rfd::MessageLevel::Error)
                    .set_description(format!("{error}\n\nEncBy stopped before opening your queue. Your previous profile is unchanged."))
                    .show();
                return Ok(());
            }
        }
    };
    let update_session = if isolated
        || instance_test
        || std::env::var_os("VIDEO_COMPRESSION_PREFERENCES_ROOT").is_some()
    {
        None
    } else {
        match updates::session() {
            Ok(session) => session,
            Err(error) => {
                rfd::MessageDialog::new()
                    .set_title("EncBy · Updates")
                    .set_description(error)
                    .show();
                return Ok(());
            }
        }
    };
    let primary = if isolated {
        None
    } else {
        match instance::claim().map_err(|message| {
            eframe::Error::AppCreation(Box::new(std::io::Error::other(message)))
        })? {
            instance::Launch::Primary(primary) => Some(primary),
            instance::Launch::Forwarded => {
                if instance_test {
                    println!(
                        "Single-instance activation forwarded; no second graphical application started."
                    );
                }
                return Ok(());
            }
        }
    };
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_active(std::env::var_os("VIDEO_COMPRESSION_SMOKE_JSON").is_none())
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!("../icon-small.png"))
                    .expect("Bundled application icon is valid"),
            )
            .with_inner_size([1240.0, 880.0])
            .with_clamp_size_to_monitor_size(true)
            .with_min_inner_size([480.0, 360.0]),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    diagnostics::record("startup", "Starting the graphical application.");
    let result = eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |creation| {
            let mut app = app::CompressionApp::new(creation);
            if welcome {
                app.open_welcome();
            }
            app.set_primary_instance(primary);
            if let Some(session) = update_session {
                app.set_update_session(session);
            }
            if let Some((settings, root)) = gui_test {
                app.enable_gui_sample_test(settings, root);
            }
            if let Some((settings, item, root)) = comparison_test {
                app.enable_gui_comparison_test(settings, item, root);
            }
            if let Some((settings, root)) = batch_test {
                app.enable_gui_batch_test(settings, root);
            }
            Ok(Box::new(app))
        }),
    );
    match &result {
        Ok(()) => diagnostics::record("exit", "The graphical application closed normally."),
        Err(error) => diagnostics::record("application-error", &error.to_string()),
    }
    result
}
