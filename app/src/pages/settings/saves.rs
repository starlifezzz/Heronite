use gpui_kit::component::input::InputState;
use gpui_kit::prelude::*;
use gpui_kit::*;
use heronite_data::models::SavesMode;
use heronite_data::settings::{EffectiveSettings, SavesEngine};
use heronite_emulation::ludusavi::{detect_ludusavi, LudusaviDetected, SystemRunner};
use heronite_emulation::saves::roots;
use heronite_emulation::settings_ext::{set_ludusavi_settings, set_saves_settings, LudusaviSettingsPatch, SavesSettingsPatch};
use heronite_i18n::{n_, tr};
use heronite_launch::SystemProbe;

use super::backup::format_time;
use super::SettingsPage;
use crate::icons::Icon;
use crate::pages::PageCtx;
use crate::theme;
use crate::ui::controls::{caption, card, card_box, help_text, segmented, toggle_row};
use crate::ui::fields::{choose_path, input_box, labeled, meta_text, new_input, on_commit, path_field, select_field};
use crate::ui::icon;

const FORMATS: [(&str, &str); 2] = [("zip", "Zip"), ("simple", n_!("Simple folder"))];
const COMPRESSIONS: [(&str, &str); 4] = [("none", n_!("None")), ("deflate", "Deflate"), ("bzip2", "Bzip2"), ("zstd", "Zstd")];
const INTERVALS: [(Option<u32>, &str); 5] = [
    (None, n_!("Off")),
    (Some(15), n_!("Every 15 minutes")),
    (Some(30), n_!("Every 30 minutes")),
    (Some(60), n_!("Every hour")),
    (Some(120), n_!("Every 2 hours")),
];

fn is_preset_interval(minutes: Option<u32>) -> bool {
    INTERVALS.iter().any(|(m, _)| *m == minutes)
}

/// The label of an interval, also of one typed into `settings.json`.
fn interval_label(minutes: Option<u32>) -> String {
    match INTERVALS.iter().find(|(m, _)| *m == minutes) {
        Some((_, l)) => tr(l).to_string(),
        // At least 5 (`LUDUSAVI_INTERVAL_RANGE` and `SAVES_INTERVAL_RANGE`): never singular.
        None => tr!("Every {n} minutes", n = minutes.unwrap_or_default()),
    }
}

/// Backups kept per game (`0` = keep every backup).
const KEEP_BACKUPS: [u32; 5] = [0, 5, 10, 20, 50];

/// Per-game backup size limit in bytes (`0` = no limit).
const MAX_BACKUP_BYTES: [u64; 6] = [0, 100_000_000, 500_000_000, 1_000_000_000, 2_000_000_000, 5_000_000_000];

fn max_backup_bytes_label(bytes: u64) -> SharedString {
    if bytes == 0 {
        tr!("Unlimited").into()
    } else if bytes % 1_000_000_000 == 0 {
        format!("{} GB", bytes / 1_000_000_000).into()
    } else {
        format!("{} MB", bytes / 1_000_000).into()
    }
}

fn keep_label(keep: u32) -> SharedString {
    if keep == 0 {
        tr!("Unlimited").into()
    } else {
        tr!("Keep last {n} backups", n = keep).into()
    }
}

fn engine_label(e: SavesEngine) -> SharedString {
    match e {
        SavesEngine::Ludusavi => tr!("Ludusavi").into(),
        SavesEngine::Native => tr!("Heronite native (experimental)").into(),
    }
}

fn engine_choices() -> Vec<SharedString> {
    SavesEngine::ALL.iter().map(|e| engine_label(*e)).collect()
}

fn engine_index(e: SavesEngine) -> usize {
    SavesEngine::ALL.iter().position(|x| *x == e).unwrap_or(0)
}

pub struct State {
    detected: Option<Option<LudusaviDetected>>,
    detecting: bool,
    binary: Entity<InputState>,
    lu_folder: Entity<InputState>,
    folder: Entity<InputState>,
    interval_input: Entity<InputState>,
    interval_custom: bool,
    details_open: Option<bool>,
    format_open: bool,
    compression_open: bool,
    interval_open: bool,
    keep_open: bool,
    max_size_open: bool,
}

impl State {
    pub fn new(ctx: &PageCtx, s: &EffectiveSettings, window: &mut Window, cx: &mut Context<SettingsPage>) -> Self {
        let binary = new_input(window, cx, &s.ludusavi.binary_path, "");
        let lu_folder = new_input(window, cx, &s.ludusavi.backup_path, "");
        on_commit(&binary, window, cx, |d: &mut SettingsPage, v, window, cx| {
            if v != d.settings.ludusavi.binary_path {
                save_ludusavi(d, LudusaviSettingsPatch { binary_path: Some(v), ..Default::default() }, cx);
                detect(d, window, cx);
            }
        });
        on_commit(&lu_folder, window, cx, |d: &mut SettingsPage, v, _, cx| {
            if v != d.settings.ludusavi.backup_path {
                save_ludusavi(d, LudusaviSettingsPatch { backup_path: Some(v), ..Default::default() }, cx);
            }
        });

        let home = crate::env::home().unwrap_or_default();
        let default = roots::backup_root(&ctx.data_paths, &s.saves, &home).display().to_string();
        let folder = new_input(window, cx, &s.saves.backup_path, &default);
        on_commit(&folder, window, cx, |d: &mut SettingsPage, v, _, cx| {
            if v != d.settings.saves.backup_path {
                save(d, SavesSettingsPatch { backup_path: Some(v), ..Default::default() }, cx);
            }
        });
        let interval_text = s.saves.interval_minutes.map(|m| m.to_string()).unwrap_or_default();
        let interval_input = new_input(window, cx, &interval_text, "5-1440");
        on_commit(&interval_input, window, cx, |d: &mut SettingsPage, v, window, cx| {
            let Ok(minutes) = v.parse::<u32>() else { return };
            if Some(minutes) != d.settings.saves.interval_minutes {
                save(d, SavesSettingsPatch { interval_minutes: Some(Some(minutes)), ..Default::default() }, cx);
            }
            let stored = d.settings.saves.interval_minutes;
            d.saves.interval_custom = !is_preset_interval(stored);
            let text = stored.map(|m| m.to_string()).unwrap_or_default();
            d.saves.interval_input.update(cx, |s, cx| s.set_value(text, window, cx));
        });
        Self {
            detected: None,
            detecting: false,
            binary,
            lu_folder,
            folder,
            interval_input,
            interval_custom: !is_preset_interval(s.saves.interval_minutes),
            details_open: None,
            format_open: false,
            compression_open: false,
            interval_open: crate::env::flag("HERONITE_DEBUG_SAVES_INTERVAL_OPEN"),
            keep_open: false,
            max_size_open: false,
        }
    }

    /// Detection finished without finding Ludusavi.
    pub(super) fn missing(&self) -> bool {
        matches!(self.detected, Some(None))
    }

    /// What detection found (`None` while detecting or when not found).
    pub(super) fn detected(&self) -> Option<&LudusaviDetected> {
        self.detected.as_ref().and_then(Option::as_ref)
    }

    /// Section shown: looks for Ludusavi once (it runs `ludusavi --version`,
    /// so never at page creation).
    pub fn shown(page: &mut SettingsPage, window: &mut Window, cx: &mut Context<SettingsPage>) {
        if page.settings.saves_engine == SavesEngine::Ludusavi && page.saves.detected.is_none() && !page.saves.detecting {
            detect(page, window, cx);
        }
    }
}

fn detect(d: &mut SettingsPage, window: &mut Window, cx: &mut Context<SettingsPage>) {
    d.saves.detected = None;
    d.saves.detecting = true;
    detect_with(d.settings.ludusavi.binary_path.clone(), window, cx);
}

/// Runs `ludusavi --version` / `config path` off the UI thread.
fn detect_with(preferred: String, window: &mut Window, cx: &mut Context<SettingsPage>) {
    cx.spawn_in(window, async move |this, cx| {
        let found = cx
            .background_spawn(async move {
                detect_ludusavi(&SystemRunner::default(), &SystemProbe, Some(&preferred).filter(|p| !p.is_empty()).map(String::as_str))
            })
            .await;
        this.update_in(cx, |d, window, cx| {
            if let Some(f) = &found {
                let (binary, folder) = (f.binary.clone(), f.backup_path.clone().unwrap_or_default());
                d.saves.binary.update(cx, |s, cx| s.set_placeholder(binary, window, cx));
                d.saves.lu_folder.update(cx, |s, cx| s.set_placeholder(folder, window, cx));
            }
            d.saves.detected = Some(found);
            d.saves.detecting = false;
            cx.notify();
        })
        .ok();
    })
    .detach();
}

/// Sets where new save backups go (also from the restore card).
pub(super) fn set_backup_folder(d: &mut SettingsPage, path: String, window: &mut Window, cx: &mut Context<SettingsPage>) {
    match d.settings.saves_engine {
        SavesEngine::Ludusavi => {
            d.saves.lu_folder.update(cx, |s, cx| s.set_value(path.clone(), window, cx));
            save_ludusavi(d, LudusaviSettingsPatch { backup_path: Some(path), ..Default::default() }, cx);
        }
        SavesEngine::Native => {
            d.saves.folder.update(cx, |s, cx| s.set_value(path.clone(), window, cx));
            save(d, SavesSettingsPatch { backup_path: Some(path), ..Default::default() }, cx);
        }
    }
}

pub(super) fn save(d: &mut SettingsPage, patch: SavesSettingsPatch, cx: &mut Context<SettingsPage>) {
    let res = set_saves_settings(&d.ctx.data_paths, &patch);
    d.saved(res, cx);
}

pub(super) fn save_ludusavi(d: &mut SettingsPage, patch: LudusaviSettingsPatch, cx: &mut Context<SettingsPage>) {
    let res = set_ludusavi_settings(&d.ctx.data_paths, &patch);
    d.saved(res, cx);
}

fn engine_picker(d: &SettingsPage, cx: &mut Context<SettingsPage>) -> Div {
    let entity = cx.entity().downgrade();
    let items: Vec<(SavesEngine, SharedString)> = SavesEngine::ALL.iter().map(|e| (*e, engine_label(*e))).collect();
    let active = d.settings.saves_engine;
    segmented("saves-engine", &items, active, true, move |e, window, cx| {
        entity
            .update(cx, |d, cx| {
                let res = heronite_data::settings::save_saves_engine(&d.ctx.data_paths, e);
                d.saved(res, cx);
                if e == SavesEngine::Ludusavi && d.saves.detected.is_none() && !d.saves.detecting {
                    detect(d, window, cx);
                }
            })
            .ok();
    })
}

pub fn render(d: &mut SettingsPage, window: &mut Window, cx: &mut Context<SettingsPage>) -> AnyElement {
    let picker = div()
        .flex()
        .flex_col()
        .child(caption(tr!("Save backup engine")))
        .child(
            div()
                .px(px(6.))
                .pb(px(8.))
                .child(meta_text(tr!("Ludusavi uses the Ludusavi program. Heronite native is the built-in experimental engine."))),
        )
        .child(card_box().py(px(12.)).gap(px(8.)).child(engine_picker(d, cx)));
    let body = match d.settings.saves_engine {
        SavesEngine::Ludusavi => render_ludusavi(d, window, cx),
        SavesEngine::Native => render_native(d, window, cx),
    };
    div().flex().flex_col().child(picker).child(div().mt(px(12.)).child(body)).into_any_element()
}

fn render_ludusavi(d: &mut SettingsPage, _window: &mut Window, cx: &mut Context<SettingsPage>) -> AnyElement {
    let l = d.settings.ludusavi.clone();
    let detected = d.saves.detected.clone();
    let config_known = detected.as_ref().and_then(|x| x.as_ref()).map(|x| x.config_path.is_some()).unwrap_or(false);
    let locked = l.use_installed_config && config_known;
    let details_open = d.saves.details_open.unwrap_or(!locked);

    let callout: AnyElement = match &detected {
        None => card_box().py(px(12.)).child(help_text(tr!("Looking for Ludusavi…"))).into_any_element(),
        Some(Some(f)) => {
            let compression = if f.format.as_deref() == Some("zip") {
                f.compression.as_ref().map(|c| format!(" / {c}")).unwrap_or_default()
            } else {
                String::new()
            };
            card_box()
                .py(px(12.))
                .child(div().text_size(px(13.)).line_height(px(18.)).text_color(theme::text_primary()).child(tr!(
                    "Found Ludusavi {version} at {binary}. Backups go to {path} ({format}{compression}).",
                    version = f.version.clone().unwrap_or_default(),
                    binary = f.binary,
                    path = f.backup_path.clone().unwrap_or_else(|| tr!("unknown").into()),
                    format = f.format.clone().unwrap_or_else(|| "simple".into()),
                    compression
                )))
                .into_any_element()
        }
        Some(None) => {
            crate::ui::ludusavi::missing_card("ludusavi-missing", cx.listener(|d, _, window, cx| detect(d, window, cx))).into_any_element()
        }
    };

    let (has_bin, has_dir) = (!l.binary_path.is_empty(), !l.backup_path.is_empty());
    let binary = path_field(
        "ludusavi-binary-pick",
        Some(tr!("Ludusavi binary")),
        &d.saves.binary,
        has_bin,
        false,
        cx.listener(move |d, _, window, cx| {
            if has_bin {
                d.saves.binary.update(cx, |s, cx| s.set_value("", window, cx));
                save_ludusavi(d, LudusaviSettingsPatch { binary_path: Some(String::new()), ..Default::default() }, cx);
                detect(d, window, cx);
            } else {
                choose_path(window, cx, false, tr!("Ludusavi binary"), |d: &mut SettingsPage, p, window, cx| {
                    d.saves.binary.update(cx, |s, cx| s.set_value(p.clone(), window, cx));
                    save_ludusavi(d, LudusaviSettingsPatch { binary_path: Some(p), ..Default::default() }, cx);
                    detect(d, window, cx);
                });
            }
        }),
    );
    let folder = path_field(
        "ludusavi-folder-pick",
        Some(tr!("Save backup folder")),
        &d.saves.lu_folder,
        has_dir,
        locked,
        cx.listener(move |d, _, window, cx| {
            if has_dir {
                d.saves.lu_folder.update(cx, |s, cx| s.set_value("", window, cx));
                save_ludusavi(d, LudusaviSettingsPatch { backup_path: Some(String::new()), ..Default::default() }, cx);
            } else {
                choose_path(window, cx, true, tr!("Save backup folder"), |d: &mut SettingsPage, p, window, cx| {
                    d.saves.lu_folder.update(cx, |s, cx| s.set_value(p.clone(), window, cx));
                    save_ludusavi(d, LudusaviSettingsPatch { backup_path: Some(p), ..Default::default() }, cx);
                });
            }
        }),
    );
    let label_of =
        |table: &[(&'static str, &'static str)], v: &str| table.iter().find(|(k, _)| *k == v).map(|(_, l)| tr(l)).unwrap_or("").to_string();
    let format = select_field(
        "ludusavi-format",
        Some(tr!("Backup format")),
        label_of(&FORMATS, &l.format),
        locked,
        d.saves.format_open,
        FORMATS.iter().map(|(k, lbl)| (tr(lbl).into(), *k == l.format)).collect(),
        cx,
        |d: &mut SettingsPage, _, cx| {
            d.saves.format_open = !d.saves.format_open;
            d.saves.compression_open = false;
            cx.notify();
        },
        |d: &mut SettingsPage, i, _, cx| {
            d.saves.format_open = false;
            save_ludusavi(d, LudusaviSettingsPatch { format: Some(FORMATS[i].0.into()), ..Default::default() }, cx);
        },
    );
    let compression = select_field(
        "ludusavi-compression",
        Some(tr!("Zip compression")),
        label_of(&COMPRESSIONS, &l.compression),
        locked || l.format != "zip",
        d.saves.compression_open,
        COMPRESSIONS.iter().map(|(k, lbl)| (tr(lbl).into(), *k == l.compression)).collect(),
        cx,
        |d: &mut SettingsPage, _, cx| {
            d.saves.compression_open = !d.saves.compression_open;
            d.saves.format_open = false;
            cx.notify();
        },
        |d: &mut SettingsPage, i, _, cx| {
            d.saves.compression_open = false;
            save_ludusavi(d, LudusaviSettingsPatch { compression: Some(COMPRESSIONS[i].0.into()), ..Default::default() }, cx);
        },
    );

    let summary = div()
        .id("ludusavi-details")
        .flex()
        .items_center()
        .gap(px(6.))
        .mt(px(14.))
        .mx(px(6.))
        .mb(px(6.))
        .cursor_pointer()
        .on_click(cx.listener(move |d, _, _, cx| {
            d.saves.details_open = Some(!details_open);
            cx.notify();
        }))
        .child(icon(if details_open { Icon::ExpandMore } else { Icon::ChevronRight }, px(16.), theme::text_muted()))
        .child(div().text_size(px(12.)).text_color(theme::text_muted()).child(tr!("Backup location & format")));

    let mut last = match &l.last_backup_at {
        Some(at) => tr!("Last save backup: {when}", when = format_time(at)),
        None => tr!("Last save backup: Never").to_string(),
    };
    if let Some(g) = &l.last_backup_game {
        last.push_str(&format!(" · {g}"));
    }
    if let Some(p) = &l.last_backup_path {
        last.push_str(&format!(" · {p}"));
    }

    // Without Ludusavi there is nothing to run: the switch can only go off.
    let can_switch = !d.saves.missing() || l.enabled;
    let can_notify = !d.saves.missing() || l.notify_only_on_failure;
    let any_auto = l.any_auto_backup();
    let enable = card([
        div()
            .when(!can_switch, |d| d.opacity(0.5))
            .child(
                toggle_row(
                    "ludusavi-enabled",
                    tr!("Back up saves when a game closes"),
                    Some(if !can_switch {
                        tr!("Install Ludusavi first: see how below.")
                    } else {
                        tr!("Default for every game. You can still turn it on or off per game.")
                    }),
                    l.enabled,
                )
                .when(can_switch, |c| {
                    c.on_click(cx.listener(move |d, _, _, cx| {
                        let on = !d.settings.ludusavi.enabled;
                        save_ludusavi(d, LudusaviSettingsPatch { enabled: Some(on), ..Default::default() }, cx);
                    }))
                }),
            )
            .into_any_element(),
        div()
            .when(!can_notify, |d| d.opacity(0.5))
            .child(
                toggle_row(
                    "ludusavi-notify-failures",
                    tr!("Only notify when a backup fails"),
                    Some(tr!("Hide notifications when an automatic save backup succeeds.")),
                    l.notify_only_on_failure,
                )
                .when(can_notify, |c| {
                    c.on_click(cx.listener(move |d, _, _, cx| {
                        let on = !d.settings.ludusavi.notify_only_on_failure;
                        save_ludusavi(d, LudusaviSettingsPatch { notify_only_on_failure: Some(on), ..Default::default() }, cx);
                    }))
                }),
            )
            .into_any_element(),
        div()
            .when(!config_known, |d| d.opacity(0.5))
            .child(
                toggle_row(
                    "ludusavi-use-config",
                    tr!("Use installed Ludusavi settings"),
                    Some(tr!("Path, zip and compression come from Ludusavi's own configuration.")),
                    l.use_installed_config,
                )
                .when(config_known, |c| {
                    c.on_click(cx.listener(move |d, _, _, cx| {
                        let on = !d.settings.ludusavi.use_installed_config;
                        save_ludusavi(d, LudusaviSettingsPatch { use_installed_config: Some(on), ..Default::default() }, cx);
                    }))
                }),
            )
            .into_any_element(),
    ]);

    let interval = card_box()
        .py(px(12.))
        .gap(px(8.))
        .child(select_field(
            "ludusavi-interval",
            Some(tr!("Also back up while playing")),
            interval_label(l.interval_minutes),
            !any_auto,
            d.saves.interval_open && any_auto,
            INTERVALS.iter().map(|(m, lbl)| (tr(lbl).into(), *m == l.interval_minutes)).collect(),
            cx,
            |d: &mut SettingsPage, _, cx| {
                d.saves.interval_open = !d.saves.interval_open;
                cx.notify();
            },
            |d: &mut SettingsPage, i, _, cx| {
                d.saves.interval_open = false;
                save_ludusavi(d, LudusaviSettingsPatch { interval_minutes: Some(INTERVALS[i].0), ..Default::default() }, cx);
            },
        ))
        .child(help_text(tr(LUDUSAVI_INTERVAL_HELP)));

    div()
        .flex()
        .flex_col()
        .child(caption(tr!("Save backups (Ludusavi)")))
        .child(div().px(px(6.)).pb(px(8.)).child(meta_text(
            tr!("When enabled, Heronite backs up the game save with Ludusavi after you close a game. Right-click a Collection card to back up that game now."),
        )))
        .child(enable)
        .child(div().mt(px(10.)).child(interval))
        .child(div().mt(px(10.)).child(callout))
        .child(summary)
        .children(details_open.then(|| {
            card_box().py(px(12.)).gap(px(12.)).child(binary).child(folder).child(format).child(compression)
        }))
        .child(div().mt(px(12.)).mx(px(6.)).child(meta_text(last)))
        .children(l.last_error.clone().map(|e| div().mt(px(8.)).mx(px(6.)).text_color(theme::danger_text()).text_size(px(13.)).child(e)))
        .into_any_element()
}

const LUDUSAVI_INTERVAL_HELP: &str = n_!("Starts with the next game you launch. Ludusavi copies the save files as they are at that moment: a game saving during the copy can leave a mixed backup, so the backup after the game closes is the one to trust. Nothing is restored on its own.");
const NATIVE_INTERVAL_HELP: &str = n_!("Starts with the next game you launch. A game saving during the copy can leave a mixed backup, so the backup after the game closes is the one to trust. Nothing is restored on its own.");

const KEEP_BACKUPS_HELP: &str = n_!(
    "Older backups beyond this limit are deleted after a new backup. Locked backups are never deleted and do not count toward the limit."
);

const COMPRESS_BACKUPS_HELP: &str = n_!("Gzip-compress each saved file when that makes it smaller; restoring decompresses it.");

const MAX_BACKUP_BYTES_HELP: &str = n_!(
    "Oldest backups are deleted once a game's backups exceed this size. Locked backups are not counted and the newest backup is always kept."
);

fn render_native(d: &mut SettingsPage, _window: &mut Window, cx: &mut Context<SettingsPage>) -> AnyElement {
    let l = d.settings.saves.clone();
    let mode = l.mode();
    let entity = cx.entity().downgrade();
    let modes = segmented(
        "saves-mode",
        &[(SavesMode::Auto, tr!("Automatic")), (SavesMode::Manual, tr!("Manual")), (SavesMode::Off, tr!("Off"))],
        mode,
        true,
        move |m, _, cx| {
            entity.update(cx, |d, cx| save(d, SavesSettingsPatch { mode: Some(m.as_str().into()), ..Default::default() }, cx)).ok();
        },
    );

    let has_dir = !l.backup_path.is_empty();
    let folder = path_field(
        "saves-folder-pick",
        Some(tr!("Backup folder")),
        &d.saves.folder,
        has_dir,
        false,
        cx.listener(move |d, _, window, cx| {
            if has_dir {
                set_backup_folder(d, String::new(), window, cx);
            } else {
                choose_path(window, cx, true, tr!("Save backup folder"), |d: &mut SettingsPage, p, window, cx| {
                    set_backup_folder(d, p, window, cx);
                });
            }
        }),
    );
    let notify = toggle_row(
        "saves-notify-failures",
        tr!("Only notify when a backup fails"),
        Some(tr!("Hide notifications when an automatic save backup succeeds.")),
        l.notify_only_on_failure,
    )
    .on_click(cx.listener(|d, _, _, cx| {
        let on = !d.settings.saves.notify_only_on_failure;
        save(d, SavesSettingsPatch { notify_only_on_failure: Some(on), ..Default::default() }, cx);
    }));

    let realtime = toggle_row(
        "saves-realtime-learning",
        tr!("Learn save locations while the game runs"),
        Some(tr!("Watch the game's folders for changes (inotify) in addition to comparing them before and after play.")),
        l.realtime_learning,
    )
    .on_click(cx.listener(|d, _, _, cx| {
        let on = !d.settings.saves.realtime_learning;
        save(d, SavesSettingsPatch { realtime_learning: Some(on), ..Default::default() }, cx);
    }));

    let compress = toggle_row("saves-compress-backups", tr!("Compress backups"), Some(tr(COMPRESS_BACKUPS_HELP)), l.compress_backups)
        .on_click(cx.listener(|d, _, _, cx| {
            let on = !d.settings.saves.compress_backups;
            save(d, SavesSettingsPatch { compress_backups: Some(on), ..Default::default() }, cx);
        }));

    let any_auto = l.any_auto_backup();
    let interval_value = if d.saves.interval_custom && l.interval_minutes.is_none() {
        tr!("Custom…").to_string()
    } else {
        interval_label(l.interval_minutes)
    };
    let interval_options: Vec<(SharedString, bool)> = INTERVALS
        .iter()
        .map(|(m, lbl)| (SharedString::from(tr(lbl)), !d.saves.interval_custom && *m == l.interval_minutes))
        .chain([(SharedString::from(tr!("Custom…")), d.saves.interval_custom)])
        .collect();
    let custom_interval = d.saves.interval_custom.then(|| labeled(tr!("Minutes"), input_box(&d.saves.interval_input, !any_auto)));
    let interval = card_box()
        .py(px(12.))
        .gap(px(8.))
        .child(select_field(
            "saves-interval",
            Some(tr!("Also back up while playing")),
            interval_value,
            !any_auto,
            d.saves.interval_open && any_auto,
            interval_options,
            cx,
            |d: &mut SettingsPage, _, cx| {
                d.saves.interval_open = !d.saves.interval_open;
                cx.notify();
            },
            |d: &mut SettingsPage, i, window, cx| {
                d.saves.interval_open = false;
                if i == INTERVALS.len() {
                    d.saves.interval_custom = true;
                    let text = d.settings.saves.interval_minutes.map(|m| m.to_string()).unwrap_or_default();
                    d.saves.interval_input.update(cx, |s, cx| s.set_value(text, window, cx));
                } else {
                    d.saves.interval_custom = false;
                    save(d, SavesSettingsPatch { interval_minutes: Some(INTERVALS[i].0), ..Default::default() }, cx);
                }
                cx.notify();
            },
        ))
        .children(custom_interval)
        .child(help_text(tr(NATIVE_INTERVAL_HELP)));

    let keep = card_box()
        .py(px(12.))
        .gap(px(8.))
        .child(select_field(
            "saves-keep-backups",
            Some(tr!("Backups kept per game")),
            keep_label(l.keep_backups),
            false,
            d.saves.keep_open,
            KEEP_BACKUPS.iter().map(|n| (keep_label(*n), *n == l.keep_backups)).collect(),
            cx,
            |d: &mut SettingsPage, _, cx| {
                d.saves.keep_open = !d.saves.keep_open;
                cx.notify();
            },
            |d: &mut SettingsPage, i, _, cx| {
                d.saves.keep_open = false;
                save(d, SavesSettingsPatch { keep_backups: Some(KEEP_BACKUPS[i]), ..Default::default() }, cx);
            },
        ))
        .child(select_field(
            "saves-max-backup-bytes",
            Some(tr!("Backup size limit per game")),
            max_backup_bytes_label(l.max_backup_bytes),
            false,
            d.saves.max_size_open,
            MAX_BACKUP_BYTES.iter().map(|n| (max_backup_bytes_label(*n), *n == l.max_backup_bytes)).collect(),
            cx,
            |d: &mut SettingsPage, _, cx| {
                d.saves.max_size_open = !d.saves.max_size_open;
                cx.notify();
            },
            |d: &mut SettingsPage, i, _, cx| {
                d.saves.max_size_open = false;
                save(d, SavesSettingsPatch { max_backup_bytes: Some(MAX_BACKUP_BYTES[i]), ..Default::default() }, cx);
            },
        ))
        .child(help_text(tr(KEEP_BACKUPS_HELP)))
        .child(help_text(tr(MAX_BACKUP_BYTES_HELP)));

    let mut last = match &l.last_backup_at {
        Some(at) => tr!("Last save backup: {when}", when = format_time(at)),
        None => tr!("Last save backup: Never").to_string(),
    };
    if let Some(g) = &l.last_backup_game {
        last.push_str(&format!(" · {g}"));
    }
    if let Some(p) = &l.last_backup_path {
        last.push_str(&format!(" · {p}"));
    }

    div()
        .flex()
        .flex_col()
        .child(caption(tr!("Save backups")))
        .child(
            div().px(px(6.)).pb(px(8.)).child(meta_text(tr!(
                "Automatic backs up saves after a game closes, Manual only when you ask, and Off stops new backups."
            ))),
        )
        .child(card_box().py(px(12.)).gap(px(8.)).child(modes))
        .child(div().mt(px(10.)).child(card([
            notify.into_any_element(),
            folder.into_any_element(),
            realtime.into_any_element(),
            compress.into_any_element(),
        ])))
        .child(div().mt(px(10.)).child(interval))
        .child(div().mt(px(10.)).child(keep))
        .child(div().mt(px(12.)).mx(px(6.)).child(meta_text(last)))
        .children(l.last_error.clone().map(|e| {
            div()
                .mt(px(8.))
                .mx(px(6.))
                .text_color(theme::danger_text())
                .text_size(px(13.))
                .child(tr!("Save backup failed: {error}", error = e))
        }))
        .into_any_element()
}

/// Console mode rows of Saves: the engine choice, then the engine's settings and restoring.
pub(super) fn console_rows(d: &SettingsPage, cx: &App) -> Vec<crate::console::list::Row> {
    use crate::console::list::Row;
    let mut rows = vec![
        Row::header(tr!("Save backup engine")),
        Row::choice("saves-engine", tr!("Save backup engine"), engine_choices(), engine_index(d.settings.saves_engine)),
    ];
    rows.extend(match d.settings.saves_engine {
        SavesEngine::Ludusavi => console_rows_ludusavi(d, cx),
        SavesEngine::Native => console_rows_native(d),
    });
    rows
}

fn console_rows_ludusavi(d: &SettingsPage, cx: &App) -> Vec<crate::console::list::Row> {
    use crate::console::list::Row;
    let l = &d.settings.ludusavi;
    let detected = d.saves.detected.clone();
    let config_known = detected.as_ref().and_then(|x| x.as_ref()).map(|x| x.config_path.is_some()).unwrap_or(false);
    let locked = l.use_installed_config && config_known;
    let found = match &detected {
        None => tr!("Looking for Ludusavi\u{2026}").to_string(),
        Some(Some(f)) => tr!("Found: {binary}", binary = f.binary),
        Some(None) => tr!("Ludusavi was not found").into(),
    };
    let mut rows = vec![
        Row::header(tr!("Save backups (Ludusavi)")),
        Row::toggle("lu-enabled", tr!("Back up saves when a game closes"), l.enabled).enabled(!d.saves.missing() || l.enabled).desc(found),
        Row::toggle("lu-notify-failures", tr!("Only notify when a backup fails"), l.notify_only_on_failure)
            .enabled(!d.saves.missing() || l.notify_only_on_failure)
            .desc(tr!("Hide notifications when an automatic save backup succeeds.")),
        Row::choice(
            "lu-interval",
            tr!("Also back up while playing"),
            INTERVALS.iter().map(|(_, x)| SharedString::from(tr(x))).collect(),
            INTERVALS.iter().position(|(m, _)| *m == l.interval_minutes).unwrap_or(0),
        )
        .enabled(l.any_auto_backup())
        .desc(tr(LUDUSAVI_INTERVAL_HELP)),
        Row::toggle("lu-config", tr!("Use Ludusavi's own settings"), l.use_installed_config)
            .enabled(config_known)
            .desc(tr!("Path, zip and compression come from Ludusavi's configuration")),
    ];
    if !locked {
        rows.push(Row::text("lu-binary", tr!("Ludusavi program"), d.saves.binary.read(cx).value().to_string()).icon(Icon::Description));
        rows.push(Row::text("lu-folder", tr!("Backup folder"), d.saves.lu_folder.read(cx).value().to_string()).icon(Icon::FolderOpen));
        let fi = FORMATS.iter().position(|(k, _)| *k == l.format).unwrap_or(0);
        rows.push(Row::choice("lu-format", tr!("Backup format"), FORMATS.iter().map(|(_, x)| SharedString::from(tr(x))).collect(), fi));
        let ci = COMPRESSIONS.iter().position(|(k, _)| *k == l.compression).unwrap_or(0);
        rows.push(
            Row::choice("lu-compression", tr!("Compression"), COMPRESSIONS.iter().map(|(_, x)| SharedString::from(tr(x))).collect(), ci)
                .enabled(l.format == "zip")
                .child_of("lu-format"),
        );
    }
    if d.saves.missing() {
        rows.splice(1..1, crate::ui::ludusavi::missing_rows("lu"));
    }
    if let Some(e) = &l.last_error {
        rows.push(Row::info("lu-error", e.clone(), "").danger());
    }
    if !d.saves.missing() {
        rows.extend(super::saves_restore::console_rows(d));
    }
    rows
}

fn console_rows_native(d: &SettingsPage) -> Vec<crate::console::list::Row> {
    use crate::console::list::Row;
    let l = &d.settings.saves;
    let modes = [SavesMode::Auto, SavesMode::Manual, SavesMode::Off];
    let mode_index = modes.iter().position(|m| *m == l.mode()).unwrap_or(0);
    let folder = if l.backup_path.trim().is_empty() {
        let home = crate::env::home().unwrap_or_default();
        roots::backup_root(&d.ctx.data_paths, l, &home).display().to_string()
    } else {
        l.backup_path.clone()
    };
    let preset_index = INTERVALS.iter().position(|(m, _)| *m == l.interval_minutes);
    let mut interval_choices: Vec<SharedString> = INTERVALS.iter().map(|(_, x)| SharedString::from(tr(x))).collect();
    interval_choices.push(SharedString::from(tr!("Custom…")));
    let mut rows = vec![
        Row::header(tr!("Save backups")),
        Row::choice("sv-mode", tr!("Back up saves"), vec![tr!("Automatic").into(), tr!("Manual").into(), tr!("Off").into()], mode_index),
        Row::toggle("sv-notify-failures", tr!("Only notify when a backup fails"), l.notify_only_on_failure)
            .desc(tr!("Hide notifications when an automatic save backup succeeds.")),
        Row::toggle("sv-realtime-learning", tr!("Learn save locations while the game runs"), l.realtime_learning)
            .desc(tr!("Watch the game's folders for changes (inotify) in addition to comparing them before and after play.")),
        Row::choice("sv-interval", tr!("Also back up while playing"), interval_choices, preset_index.unwrap_or(INTERVALS.len()))
            .enabled(l.any_auto_backup())
            .desc(tr(NATIVE_INTERVAL_HELP)),
        Row::choice(
            "sv-keep-backups",
            tr!("Backups kept per game"),
            KEEP_BACKUPS.iter().map(|n| keep_label(*n)).collect(),
            KEEP_BACKUPS.iter().position(|n| *n == l.keep_backups).unwrap_or(0),
        )
        .desc(tr(KEEP_BACKUPS_HELP)),
        Row::choice(
            "sv-max-backup-bytes",
            tr!("Backup size limit per game"),
            MAX_BACKUP_BYTES.iter().map(|n| max_backup_bytes_label(*n)).collect(),
            MAX_BACKUP_BYTES.iter().position(|n| *n == l.max_backup_bytes).unwrap_or(0),
        )
        .desc(tr(MAX_BACKUP_BYTES_HELP)),
        Row::toggle("sv-compress-backups", tr!("Compress backups"), l.compress_backups).desc(tr(COMPRESS_BACKUPS_HELP)),
        Row::text("sv-folder", tr!("Backup folder"), folder).icon(Icon::FolderOpen),
    ];
    if preset_index.is_none() {
        let minutes = l.interval_minutes.map(|m| m.to_string()).unwrap_or_default();
        rows.push(Row::text("sv-interval-minutes", tr!("Minutes"), minutes).enabled(l.any_auto_backup()));
    }
    if let Some(e) = &l.last_error {
        rows.push(Row::info("sv-error", e.clone(), "").danger());
    }
    rows.extend(super::saves_restore::console_rows(d));
    rows
}

pub(super) fn console_apply(
    d: &mut SettingsPage,
    outcome: crate::console::list::Outcome,
    window: &mut Window,
    cx: &mut Context<SettingsPage>,
) {
    use crate::console::list::{Outcome, Value};
    match &outcome {
        Outcome::Changed(id, Value::Choice { index, .. }) if id.as_ref() == "saves-engine" => {
            if let Some(e) = SavesEngine::ALL.get(*index) {
                let res = heronite_data::settings::save_saves_engine(&d.ctx.data_paths, *e);
                d.saved(res, cx);
                if *e == SavesEngine::Ludusavi && d.saves.detected.is_none() && !d.saves.detecting {
                    detect(d, window, cx);
                }
            }
        }
        _ => match d.settings.saves_engine {
            SavesEngine::Ludusavi => console_apply_ludusavi(d, &outcome, window, cx),
            SavesEngine::Native => console_apply_native(d, &outcome, window, cx),
        },
    }
    cx.notify();
}

fn console_apply_ludusavi(
    d: &mut SettingsPage,
    outcome: &crate::console::list::Outcome,
    window: &mut Window,
    cx: &mut Context<SettingsPage>,
) {
    use crate::console::browser::PickKind;
    use crate::console::list::{Outcome, Value};
    match outcome {
        Outcome::Changed(id, Value::Toggle(on)) => match id.as_ref() {
            "lu-enabled" if !*on || !d.saves.missing() => {
                save_ludusavi(d, LudusaviSettingsPatch { enabled: Some(*on), ..Default::default() }, cx)
            }
            "lu-notify-failures" if !*on || !d.saves.missing() => {
                save_ludusavi(d, LudusaviSettingsPatch { notify_only_on_failure: Some(*on), ..Default::default() }, cx)
            }
            "lu-config" => save_ludusavi(d, LudusaviSettingsPatch { use_installed_config: Some(*on), ..Default::default() }, cx),
            _ => {}
        },
        Outcome::Changed(id, Value::Choice { index, .. }) if id.as_ref() == "lu-interval" => {
            save_ludusavi(d, LudusaviSettingsPatch { interval_minutes: Some(INTERVALS[*index].0), ..Default::default() }, cx)
        }
        Outcome::Changed(id, Value::Choice { index, .. }) if id.as_ref() == "lu-format" => {
            save_ludusavi(d, LudusaviSettingsPatch { format: Some(FORMATS[*index].0.into()), ..Default::default() }, cx)
        }
        Outcome::Changed(id, Value::Choice { index, .. }) if id.as_ref() == "lu-compression" => {
            save_ludusavi(d, LudusaviSettingsPatch { compression: Some(COMPRESSIONS[*index].0.into()), ..Default::default() }, cx)
        }
        Outcome::Activate(id) if id.as_ref() == "lu-download" => crate::ui::ludusavi::open_download(),
        Outcome::Activate(id) if id.as_ref() == "lu-look-again" => detect(d, window, cx),
        Outcome::Activate(id) if id.as_ref() == "lu-binary" => {
            d.console_browse(tr!("Ludusavi program"), PickKind::File(Vec::new()), None, window, cx, |d, path, window, cx| {
                d.saves.binary.update(cx, |s, cx| s.set_value(path.clone(), window, cx));
                save_ludusavi(d, LudusaviSettingsPatch { binary_path: Some(path), ..Default::default() }, cx);
                detect(d, window, cx);
            });
        }
        Outcome::Activate(id) if id.as_ref() == "lu-folder" => {
            let start = Some(std::path::PathBuf::from(d.saves.lu_folder.read(cx).value().to_string()));
            d.console_browse(tr!("Ludusavi backup folder"), PickKind::Folder, start, window, cx, |d, path, window, cx| {
                d.saves.lu_folder.update(cx, |s, cx| s.set_value(path.clone(), window, cx));
                save_ludusavi(d, LudusaviSettingsPatch { backup_path: Some(path), ..Default::default() }, cx);
            });
        }
        _ => {
            super::saves_restore::console_apply(d, outcome, window, cx);
        }
    }
}

fn edit_interval_minutes(d: &mut SettingsPage, window: &mut Window, cx: &mut Context<SettingsPage>) {
    let initial = d.settings.saves.interval_minutes.map(|m| m.to_string()).unwrap_or_default();
    let title = tr!("Minutes").to_string();
    d.console_osk(&title, &initial, window, cx, |d, text, window, cx| {
        let Ok(minutes) = text.trim().parse::<u32>() else { return };
        save(d, SavesSettingsPatch { interval_minutes: Some(Some(minutes)), ..Default::default() }, cx);
        let stored = d.settings.saves.interval_minutes;
        d.saves.interval_custom = !is_preset_interval(stored);
        let text = stored.map(|m| m.to_string()).unwrap_or_default();
        d.saves.interval_input.update(cx, |s, cx| s.set_value(text, window, cx));
    });
}

fn console_apply_native(
    d: &mut SettingsPage,
    outcome: &crate::console::list::Outcome,
    window: &mut Window,
    cx: &mut Context<SettingsPage>,
) {
    use crate::console::browser::PickKind;
    use crate::console::list::{Outcome, Value};
    let modes = [SavesMode::Auto, SavesMode::Manual, SavesMode::Off];
    match outcome {
        Outcome::Changed(id, Value::Toggle(on)) if id.as_ref() == "sv-notify-failures" => {
            save(d, SavesSettingsPatch { notify_only_on_failure: Some(*on), ..Default::default() }, cx);
        }
        Outcome::Changed(id, Value::Toggle(on)) if id.as_ref() == "sv-realtime-learning" => {
            save(d, SavesSettingsPatch { realtime_learning: Some(*on), ..Default::default() }, cx);
        }
        Outcome::Changed(id, Value::Choice { index, .. }) if id.as_ref() == "sv-mode" => {
            if let Some(m) = modes.get(*index) {
                save(d, SavesSettingsPatch { mode: Some(m.as_str().into()), ..Default::default() }, cx);
            }
        }
        Outcome::Changed(id, Value::Choice { index, .. }) if id.as_ref() == "sv-interval" => {
            if let Some((m, _)) = INTERVALS.get(*index) {
                save(d, SavesSettingsPatch { interval_minutes: Some(*m), ..Default::default() }, cx);
            } else {
                edit_interval_minutes(d, window, cx);
            }
        }
        Outcome::Activate(id) if id.as_ref() == "sv-interval-minutes" => {
            edit_interval_minutes(d, window, cx);
        }
        Outcome::Changed(id, Value::Choice { index, .. }) if id.as_ref() == "sv-keep-backups" => {
            if let Some(n) = KEEP_BACKUPS.get(*index) {
                save(d, SavesSettingsPatch { keep_backups: Some(*n), ..Default::default() }, cx);
            }
        }
        Outcome::Changed(id, Value::Choice { index, .. }) if id.as_ref() == "sv-max-backup-bytes" => {
            if let Some(n) = MAX_BACKUP_BYTES.get(*index) {
                save(d, SavesSettingsPatch { max_backup_bytes: Some(*n), ..Default::default() }, cx);
            }
        }
        Outcome::Changed(id, Value::Toggle(on)) if id.as_ref() == "sv-compress-backups" => {
            save(d, SavesSettingsPatch { compress_backups: Some(*on), ..Default::default() }, cx);
        }
        Outcome::Activate(id) if id.as_ref() == "sv-folder" => {
            let home = crate::env::home().unwrap_or_default();
            let start = Some(roots::backup_root(&d.ctx.data_paths, &d.settings.saves, &home));
            d.console_browse(tr!("Save backup folder"), PickKind::Folder, start, window, cx, |d, path, window, cx| {
                set_backup_folder(d, path, window, cx)
            });
        }
        _ => {
            super::saves_restore::console_apply(d, outcome, window, cx);
        }
    }
}
