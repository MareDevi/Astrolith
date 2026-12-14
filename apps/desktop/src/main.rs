#[cfg(debug_assertions)]
mod spikes {
    pub mod editor;
    pub mod layout;
}

#[cfg(debug_assertions)]
use gpui_kit::{AppContext, WindowOptions};

struct AstrolithAssets;

impl gpui_kit::AssetSource for AstrolithAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        let logo = match path {
            "astrolith-dark.svg" => Some(include_bytes!("../assets/astrolith-dark.svg").as_slice()),
            "astrolith-light.svg" => {
                Some(include_bytes!("../assets/astrolith-light.svg").as_slice())
            }
            _ => None,
        };
        match logo {
            Some(bytes) => Ok(Some(std::borrow::Cow::Borrowed(bytes))),
            None => gpui_kit::assets::AllAssets.load(path),
        }
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<gpui_kit::SharedString>> {
        let mut assets = gpui_kit::assets::AllAssets.list(path)?;
        for logo in ["astrolith-dark.svg", "astrolith-light.svg"] {
            if logo.starts_with(path) {
                assets.push(logo.into());
            }
        }
        Ok(assets)
    }
}

/// The M00 spikes are development-only windows. A release binary that is asked
/// for one must say so instead of falling through to the application window.
#[cfg(not(debug_assertions))]
fn refuse_spike_request() {
    if let Some(argument) = std::env::args()
        .skip(1)
        .find(|argument| argument.starts_with("--spike="))
    {
        eprintln!(
            "{argument} is unavailable: the M00 spikes are compiled only in development builds."
        );
        std::process::exit(2);
    }
}

fn main() {
    if std::env::args()
        .skip(1)
        .any(|argument| argument == "--version" || argument == "-V")
    {
        println!("astrolith {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let config = astrolith_observability::LogConfig::from_env();
    for warning in &config.warnings {
        eprintln!("Logging configuration: {warning}");
    }
    let log_guard = match astrolith_observability::init(config) {
        Ok(guard) => Some(guard),
        Err(error) => {
            eprintln!("Could not initialize logging: {error}");
            None
        }
    };
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        pid = std::process::id(),
        log_directory = ?log_guard
            .as_ref()
            .and_then(astrolith_observability::LogGuard::log_directory),
        "Astrolith starting"
    );

    #[cfg(not(debug_assertions))]
    refuse_spike_request();

    gpui_kit::application()
        .with_assets(AstrolithAssets)
        .run(move |cx| {
            astrolith_gpui::extend_i18n();
            gpui_kit::init(cx);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            #[cfg(debug_assertions)]
            {
                let editor_spike = std::env::args().any(|argument| argument == "--spike=editor");
                let layout_spike = std::env::args().any(|argument| argument == "--spike=layout");
                if layout_spike {
                    tracing::info!("starting the layout spike");
                } else if editor_spike {
                    tracing::info!("starting the editor spike");
                }

                if layout_spike {
                    let task =
                        gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                            window.set_window_title("Astrolith · Layout spike");
                            cx.new(|cx| spikes::layout::LayoutSpike::new(window, cx))
                        });
                    cx.spawn(async move |_| {
                        if let Err(error) = task.await {
                            tracing::error!(error = %format_args!("{error:#}"), "could not open the layout spike");
                            eprintln!("Could not open the layout spike: {error:#}");
                            std::process::exit(1);
                        }
                    })
                    .detach();
                    return;
                }

                if editor_spike {
                    spikes::editor::EditorSpike::bind_keys(cx);
                    let task =
                        gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                            window.set_window_title("Astrolith · Editor spike");
                            cx.new(|cx| spikes::editor::EditorSpike::new(window, cx))
                        });
                    cx.spawn(async move |_| {
                        if let Err(error) = task.await {
                            tracing::error!(error = %format_args!("{error:#}"), "could not open the editor spike");
                            eprintln!("Could not open the editor spike: {error:#}");
                            std::process::exit(1);
                        }
                    })
                    .detach();
                    return;
                }
            }

            astrolith_gpui::open(cx);
        });
    tracing::info!("Astrolith exiting");
    drop(log_guard);
}
