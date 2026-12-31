//! Native-only functionality: serving bundled assets to the webview and self-updating.

use dioxus::desktop::{use_asset_handler, wry::http::Response};
use dioxus::prelude::*;
use include_dir::{Dir, include_dir};

static ACTION_ICONS: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/../assets/action-icons");
static ICON_FONT: &[u8] =
    include_bytes!("../../assets/fonts/XIV_Icon_Recreations/XIV_Icon_Recreations.ttf");

/// Decodes `%XX` escape sequences in a URL path.
fn percent_decode(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = path.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            decoded.push(byte);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn respond(content_type: &str, body: Option<&'static [u8]>) -> Response<Vec<u8>> {
    match body {
        Some(body) => Response::builder()
            .header("Content-Type", content_type)
            .body(body.to_vec())
            .unwrap(),
        None => Response::builder().status(404).body(Vec::new()).unwrap(),
    }
}

/// Serves the files that the web version loads from the server.
pub fn use_native_asset_handlers() {
    use_asset_handler("action-icons", |request, responder| {
        let path = percent_decode(request.uri().path());
        let file = path
            .trim_start_matches('/')
            .strip_prefix("action-icons/")
            .and_then(|relative_path| ACTION_ICONS.get_file(relative_path));
        responder.respond(respond("image/webp", file.map(include_dir::File::contents)));
    });
    use_asset_handler("fonts", |request, responder| {
        let body = request
            .uri()
            .path()
            .ends_with("XIV_Icon_Recreations.ttf")
            .then_some(ICON_FONT);
        responder.respond(respond("font/ttf", body));
    });
}

/// Applies the configured zoom level to the webview whenever it changes.
pub fn use_zoom(app_context: Signal<crate::context::AppContext>) {
    let window = dioxus::desktop::use_window();
    let webview_zoom_percentage =
        use_memo(move || app_context.read().app_config.webview_zoom_percentage);
    use_effect(move || {
        let scale_factor = f64::from(webview_zoom_percentage()) / 100.0;
        if let Err(error) = window.webview.zoom(scale_factor) {
            log::error!("Failed to set zoom level: {error}");
        }
    });
}

#[cfg(feature = "detect-update")]
pub mod update {
    use std::error::Error;
    use std::sync::{LazyLock, Mutex, OnceLock};

    use dioxus::prelude::*;

    use raphael_translations::t;

    use crate::storage::{load, save_single_value};

    pub const IGNORED_UPDATE_VERSION: &str = "IGNORED_UPDATE_VERSION";

    const GH_RELEASE_API: &str =
        "https://api.github.com/repos/KonaeAkira/raphael-rs/releases/latest";
    const GH_RELEASE_URL: &str = "https://github.com/KonaeAkira/raphael-rs/releases/latest";

    static CURRENT_VERSION: LazyLock<semver::Version> =
        LazyLock::new(|| semver::Version::parse(env!("CARGO_PKG_VERSION")).unwrap());
    static LATEST_VERSION: OnceLock<LatestVersion> = OnceLock::new();

    static UPDATE_STATUS: LazyLock<Mutex<UpdateStatus>> = LazyLock::new(Mutex::default);
    pub static UPDATE_STATUS_SIGNAL: GlobalSignal<UpdateStatus> =
        GlobalSignal::new(|| UpdateStatus::Fetching);

    #[derive(Debug, Clone)]
    struct LatestVersion {
        pub version: semver::Version,
        pub asset_url: Option<String>,
    }

    #[derive(Debug, Clone, Default, PartialEq)]
    pub enum UpdateStatus {
        #[default]
        Fetching,
        UpToDate,
        Available,
        AvailableInactive,
        #[cfg(feature = "auto-update")]
        Updating,
        #[cfg(feature = "auto-update")]
        Error(String),
        #[cfg(feature = "auto-update")]
        Success,
    }

    fn set_update_status(status: UpdateStatus) {
        *UPDATE_STATUS.lock().unwrap() = status;
    }

    pub fn check_for_update() {
        #[derive(serde::Deserialize)]
        struct Asset {
            name: String,
            browser_download_url: String,
        }
        #[derive(serde::Deserialize)]
        struct ApiResponse {
            tag_name: String,
            assets: Vec<Asset>,
        }
        let fetch_latest_version = || -> Result<(), Box<dyn Error>> {
            let parsed_response: ApiResponse = ureq::get(GH_RELEASE_API).call()?.into_json()?;
            let latest_version =
                semver::Version::parse(parsed_response.tag_name.trim_start_matches('v'))?;
            let asset_url = parsed_response
                .assets
                .into_iter()
                .find(|asset| is_compatible_executable(&asset.name))
                .map(|asset| asset.browser_download_url);
            if let Err(LatestVersion { version, .. }) = LATEST_VERSION.set(LatestVersion {
                version: latest_version.clone(),
                asset_url,
            }) {
                log::error!(
                    "Latest version info (for {version}) was already fetched. The current implementation assumes this happens only once!"
                )
            }
            if CURRENT_VERSION.ge(&latest_version) {
                log::info!("Already up-to-date. Latest version: {latest_version}.");
                set_update_status(UpdateStatus::UpToDate);
                return Ok(());
            }
            if let Some(ignored_version) =
                load::<String>(IGNORED_UPDATE_VERSION).and_then(|s| semver::Version::parse(&s).ok())
                && latest_version == ignored_version
            {
                log::info!("Latest version was previously ignored: {latest_version}.");
                set_update_status(UpdateStatus::AvailableInactive);
                return Ok(());
            }

            set_update_status(UpdateStatus::Available);
            Ok(())
        };
        std::thread::spawn(move || {
            if let Err(error) = fetch_latest_version() {
                log::error!("Error when fetching latest version: {error}");
            }
        });
    }

    /// Release assets are named `Raphael_<arch>_<os>[.exe]`.
    ///
    /// The capitalized prefix is deliberate: versions before the Dioxus rewrite matched a lowercase
    /// `raphael` prefix. Those versions therefore find no compatible asset and only show the release
    /// page instead of auto-updating. The `notes` job in `.github/workflows/release.yaml` appends
    /// `.github/RELEASE_TEMPLATE.md`, which lists the new runtime requirements, to every release.
    fn is_compatible_executable(asset_name: &str) -> bool {
        use std::env::consts::{ARCH, OS};
        asset_name.starts_with("Raphael") && asset_name.contains(ARCH) && asset_name.contains(OS)
    }

    #[cfg(feature = "auto-update")]
    fn download_and_replace_executable(asset_url: &str) {
        use std::io::Write;

        let asset_url = asset_url.to_owned();
        let download_and_replace = move || -> Result<(), Box<dyn Error>> {
            let mut response = ureq::get(&asset_url).call()?.into_reader();
            let mut temp_exe = tempfile::NamedTempFile::new()?;
            std::io::copy(&mut response, &mut temp_exe)?;
            temp_exe.flush()?;
            self_replace::self_replace(&temp_exe)?;
            set_update_status(UpdateStatus::Success);
            Ok(())
        };
        std::thread::spawn(move || {
            if let Err(error) = download_and_replace() {
                let error_message = format!("{error:?}");
                log::error!("Error when updating to latest version: {error_message}");
                set_update_status(UpdateStatus::Error(error_message));
            }
        });
    }

    #[component]
    pub fn UpdateDialogs() -> Element {
        let locale = crate::ui::use_app_context().read().locale;
        // The update status is changed from background threads, so it is polled.
        let mut signal_sync_future = use_future(move || async move {
            loop {
                let current = UPDATE_STATUS.lock().unwrap().clone();
                if *UPDATE_STATUS_SIGNAL.peek() != current {
                    *UPDATE_STATUS_SIGNAL.write() = current;
                }
                crate::platform::sleep(web_time::Duration::from_millis(250)).await;
            }
        });

        let close = move || {
            set_update_status(UpdateStatus::AvailableInactive);
            *UPDATE_STATUS_SIGNAL.write() = UpdateStatus::AvailableInactive;
        };
        let ignore = move |latest_version: &semver::Version| {
            save_single_value(
                IGNORED_UPDATE_VERSION.to_owned(),
                format!("\"{latest_version}\""),
            );
            log::info!("Ignored latest version: {latest_version}.");
            set_update_status(UpdateStatus::AvailableInactive);
            *UPDATE_STATUS_SIGNAL.write() = UpdateStatus::AvailableInactive;
        };

        match UPDATE_STATUS_SIGNAL() {
            UpdateStatus::Fetching => rsx! {},
            UpdateStatus::UpToDate | UpdateStatus::AvailableInactive => {
                signal_sync_future.cancel();
                rsx! {}
            }
            UpdateStatus::Available => {
                let LatestVersion {
                    version: latest_version,
                    #[cfg_attr(not(feature = "auto-update"), expect(unused_variables))]
                    asset_url,
                } = LATEST_VERSION.wait();
                signal_sync_future.cancel();
                #[cfg(feature = "auto-update")]
                {
                    rsx! {
                        crate::ui::Modal {
                            title: t!(locale, "New version available!"),
                            size: "sm",
                            onclose: move |_| close(),
                            footer: rsx! {
                                if let Some(asset_url) = asset_url {
                                    button {
                                        class: "btn primary",
                                        onclick: move |_| {
                                            set_update_status(UpdateStatus::Updating);
                                            *UPDATE_STATUS_SIGNAL.write() = UpdateStatus::Updating;
                                            signal_sync_future.restart();
                                            download_and_replace_executable(asset_url);
                                        },
                                        {t!(locale, "Update")}
                                    }
                                }
                                button { class: "btn", onclick: move |_| ignore(latest_version), {t!(locale, "Ignore")} },
                                button { class: "btn", onclick: move |_| close(), {t!(locale, "Close")} }
                            },
                            p {
                                "v{*CURRENT_VERSION} → v{latest_version} "
                                a { href: GH_RELEASE_URL, target: "_blank", {t!(locale, "(view on GitHub)")} }
                            }
                        }
                    }
                }
                #[cfg(not(feature = "auto-update"))]
                {
                    rsx! {
                        crate::ui::Modal {
                            title: t!(locale, "New version available!"),
                            size: "sm",
                            onclose: move |_| close(),
                            footer: rsx! {
                                button { class: "btn", onclick: move |_| ignore(latest_version), {t!(locale, "Ignore")} },
                                button { class: "btn", onclick: move |_| close(), {t!(locale, "Close")} }
                            },
                            p {
                                "v{*CURRENT_VERSION} → v{latest_version} "
                                a { href: GH_RELEASE_URL, target: "_blank", {t!(locale, "(view on GitHub)")} }
                            }
                        }
                    }
                }
            }
            #[cfg(feature = "auto-update")]
            UpdateStatus::Updating => rsx! {
                crate::ui::Modal {
                    title: t!(locale, "Updating..."),
                    size: "xs",
                    closable: false,
                    onclose: |_| {},
                    div { class: "solving",
                        div { class: "spinner" }
                    }
                }
            },
            #[cfg(feature = "auto-update")]
            UpdateStatus::Error(message) => rsx! {
                crate::ui::Modal {
                    title: t!(locale, "Error"),
                    size: "sm",
                    onclose: move |_| close(),
                    footer: rsx! {
                        button { class: "btn primary block", onclick: move |_| close(), {t!(locale, "Close")} }
                    },
                    pre { class: "error-text", "{message}" }
                }
            },
            #[cfg(feature = "auto-update")]
            UpdateStatus::Success => rsx! {
                crate::ui::Modal {
                    title: t!(locale, "Success"),
                    size: "sm",
                    onclose: move |_| close(),
                    footer: rsx! {
                        button {
                            class: "btn primary block",
                            // Close the application so that the user reopens the updated version.
                            onclick: move |_| dioxus::desktop::window().close(),
                            {t!(locale, "Close")}
                        }
                    },
                    p { {t!(locale, "Reopen the application for the updated version.")} }
                }
            },
        }
    }
}
