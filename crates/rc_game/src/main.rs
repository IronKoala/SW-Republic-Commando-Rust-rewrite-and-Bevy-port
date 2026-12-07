//! rc_game: the game. One program with the menus, settings, controls,
//! on-screen display and music, which every other part of the game plugs
//! into (see docs/PLUGINS.md).
//!
//! Usage:
//!   rc_game [--settings FILE] [--map NAME] [--script] [--frames N] [--log-input]
//!
//! `--settings` picks the settings file (default `settings.toml` in the
//! folder you run from; written with defaults if missing). `--map` skips the
//! menus and loads that map. `--script` plays a fixed route through the menus
//! and a level instead of reading the keyboard, checks every step, and exits
//! with code 0 if all passed. `--frames N` closes after N frames.
//! `--log-input` writes every button press and the move, look and gyro
//! numbers to the log, to check a controller.
//! Everything is logged to `logs/rc_game.log`.

mod cutscene;
mod debriefing;
mod hints;
mod loading_screen;
mod display;
mod graphics;
mod graphics_presets;
mod helmet;
mod hud;
mod input;
mod levels;
mod menu;
mod menu_video;
mod music;
mod objective_tracker;
mod option_settings;
mod original_credits;
mod original_hud;
mod original_lists;
mod original_menu;
mod original_pause;
mod original_profiles;
mod original_saves;
mod panini;
mod player;
mod rebind;
mod screenshot;
mod script;
mod settings;
mod sound_options;
mod subtitles;
mod theme;
mod title_card;
mod visor;

use bevy::prelude::*;
use bevy::window::PresentMode;
use rc_game_core::{CorePlugin, CurrentLevel, GameLog, GamePaths, GameSet, GameState};
use settings::{Settings, SettingsPath};
use std::path::PathBuf;

const LOG_PATH: &str = "logs/rc_game.log";

#[derive(Resource)]
struct ExitAfter(Option<u32>);

/// Starting straight into a map (`--map`).
#[derive(Resource)]
struct StartMap(Option<String>);

fn boot(
    start: Res<StartMap>,
    mut current: ResMut<CurrentLevel>,
    mut next: ResMut<NextState<GameState>>,
    log: Res<GameLog>,
) {
    match &start.0 {
        Some(m) => {
            log.line(format!("boot: --map {m}, skipping the menus"));
            current.map = Some(m.clone());
            next.set(GameState::Loading);
        }
        None => next.set(GameState::MainMenu),
    }
}

fn log_states(
    state: Res<State<GameState>>,
    play: Option<Res<State<rc_game_core::Play>>>,
    log: Res<GameLog>,
) {
    if state.is_changed() {
        log.line(format!("state: {:?}", state.get()));
    }
    if let Some(p) = play {
        if p.is_changed() {
            log.line(format!("state: play {:?}", p.get()));
        }
    }
}

/// Frame times over the last few seconds, for the speed readout.
#[derive(Default)]
struct FrameTimes {
    since: f64,
    frames: u32,
    total: f64,
    worst: f64,
}

/// Seconds between speed readouts in the log.
const SPEED_EVERY: f64 = 5.0;

fn count_frames(
    mut frames: Local<u32>,
    mut times: Local<FrameTimes>,
    time: Res<Time<Real>>,
    entities: Query<()>,
    exit_after: Res<ExitAfter>,
    mut exit: MessageWriter<AppExit>,
    log: Res<GameLog>,
) {
    *frames += 1;
    // Speed readout: frames per second, average and slowest frame, and how
    // many things (entities) the game holds, every few seconds.
    let dt = time.delta_secs_f64();
    times.frames += 1;
    times.total += dt;
    times.worst = times.worst.max(dt);
    let now = time.elapsed_secs_f64();
    if now - times.since >= SPEED_EVERY && times.frames > 1 {
        let (sweeps, tested, ms) = rc_movement::triangles::take_counts();
        let per = |x: f64| x / times.frames as f64;
        log.line(format!(
            "speed: {:.0} frames per second, average {:.1} ms, slowest {:.1} ms ({} frames), {} entities; collision per frame: {:.0} sweeps, {:.0} triangles looked at, {:.1} ms",
            times.frames as f64 / times.total.max(1e-6),
            times.total / times.frames as f64 * 1000.0,
            times.worst * 1000.0,
            times.frames,
            entities.iter().count(),
            per(sweeps as f64),
            per(tested as f64),
            per(ms)
        ));
        *times = FrameTimes {
            since: now,
            ..default()
        };
    }
    if let Some(n) = exit_after.0 {
        if *frames >= n {
            log.line(format!("{n} frames done, closing"));
            exit.write(AppExit::Success);
        }
    }
}

/// The menu camera clears the screen itself when there is no 3D view under
/// it (in the menus), and draws on top of the 3D view during play.
fn menu_camera_clear(
    views: Query<(), With<rc_game_core::PlayerCamera>>,
    mut ui: Query<&mut Camera, With<IsDefaultUiCamera>>,
) {
    let menus = views.is_empty();
    for mut c in &mut ui {
        let clears = matches!(c.clear_color, ClearColorConfig::Default);
        if clears != menus {
            c.clear_color = if menus {
                ClearColorConfig::Default
            } else {
                ClearColorConfig::None
            };
        }
    }
}

fn main() -> AppExit {
    let mut settings_file: Option<PathBuf> = None;
    let mut map = None;
    let mut use_script = false;
    let mut frames = None;
    let mut log_input = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--settings" => settings_file = args.next().map(PathBuf::from),
            "--map" => map = args.next(),
            "--script" => use_script = true,
            "--frames" => frames = args.next().and_then(|n| n.parse().ok()),
            "--log-input" => log_input = true,
            other => {
                eprintln!("unknown option {other}");
                eprintln!(
                    "usage: rc_game [--settings FILE] [--map NAME] [--script] [--frames N] [--log-input]"
                );
                return AppExit::from_code(2);
            }
        }
    }
    let log = match GameLog::create(std::path::Path::new(LOG_PATH)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("can't create {LOG_PATH}: {e}");
            return AppExit::from_code(1);
        }
    };
    log.line(format!("rc_game {}", env!("CARGO_PKG_VERSION")));
    // A crash's reason goes into the log too, not only the terminal, where
    // it scrolls away under Bevy's shutdown warnings.
    {
        let log = log.clone();
        let terminal = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            log.crash_line(format!(
                "CRASH in thread {}: {info}",
                thread.name().unwrap_or("unnamed")
            ));
            terminal(info);
        }));
    }

    // A scripted run uses its own settings file, so it never changes yours.
    let settings_path = settings_file.unwrap_or_else(|| {
        PathBuf::from(if use_script {
            "logs/rc_game_script_settings.toml"
        } else {
            "settings.toml"
        })
    });
    let settings = match Settings::load_or_create(&settings_path) {
        Ok((s, note)) => {
            log.line(note);
            s
        }
        Err(e) => {
            log.line(format!("ERROR in the settings file {e}"));
            return AppExit::from_code(1);
        }
    };

    log.line(format!(
        "difficulty: {:?} (damage to the player x{:.2})",
        settings.game.difficulty,
        settings.game.difficulty.damage_to_player()
    ));
    let (tried, found) = settings::find_game_folder(&settings);
    for t in &tried {
        log.line(format!("game folder: tried {}", t.display()));
    }
    let game_dir = match &found {
        Some(d) => {
            log.line(format!("game folder: using {}", d.display()));
            d.clone()
        }
        None => {
            log.line("game folder: NOT FOUND; set [game] folder in the settings file");
            tried.first().cloned().unwrap_or_default()
        }
    };
    let paths = GamePaths::new(game_dir, settings.data_dirs());
    // A scripted run saves into its own folder, emptied first, so it never
    // touches your saves and always starts the same way.
    let save_folder = if use_script {
        let d = PathBuf::from("logs/script_saves");
        let _ = std::fs::remove_dir_all(&d);
        d
    } else if settings.save.folder.trim().is_empty() {
        rc_save::file::default_folder(rc_save::file::System::this(), |k| std::env::var(k).ok())
    } else {
        PathBuf::from(settings.save.folder.trim())
    };
    // The saves of the profile chosen last (`original_profiles.rs`); none
    // chosen yet, the PROFILES page opens first.
    let profile = original_profiles::Profile::at_start(&save_folder, &settings.save.profile);
    match &profile.name {
        Some(n) => log.line(format!("profiles: {n:?}, saves in {}", profile.saves().display())),
        None if settings.save.profile.trim().is_empty() => {
            log.line("profiles: none chosen yet; the PROFILES page opens first")
        }
        None => log.line(format!(
            "profiles: {:?} has no folder in {}; the PROFILES page opens first",
            settings.save.profile.trim(),
            save_folder.display()
        )),
    }
    let save_folder = profile.saves();
    for d in &paths.data_dirs {
        log.line(format!(
            "data folder: {}{}",
            d.display(),
            if d.is_dir() { "" } else { " (missing)" }
        ));
    }

    let bindings = paths
        .data_file(&settings.controls.bindings)
        .ok_or_else(|| {
            format!(
                "{} not found in the data folders",
                settings.controls.bindings
            )
        })
        .and_then(|p| {
            let t = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
            log.line(format!("controls from {}", p.display()));
            input::Bindings::parse(&t).map_err(|e| format!("{}: {e}", p.display()))
        });
    let base_bindings = match bindings {
        Ok(b) => b,
        Err(e) => {
            log.line(format!("ERROR in the controls file: {e}"));
            return AppExit::from_code(1);
        }
    };
    // The player's own changes, saved by the game next to the settings file.
    let user_bindings = settings_path
        .parent()
        .unwrap_or(std::path::Path::new(""))
        .join(&settings.controls.user_bindings);
    let bindings = match std::fs::read_to_string(&user_bindings) {
        Ok(t) => match base_bindings.with_changes(&t) {
            Ok(b) => {
                log.line(format!(
                    "controls: your changes from {}",
                    user_bindings.display()
                ));
                b
            }
            Err(e) => {
                log.line(format!(
                    "ERROR in {}: {e}; using the default controls",
                    user_bindings.display()
                ));
                base_bindings.clone()
            }
        },
        Err(_) => base_bindings.clone(),
    };
    log.line(format!(
        "controls: {} keyboard, {} mouse, {} gamepad bindings; touch {}",
        bindings.keys.len(),
        bindings.mouse.len(),
        bindings.pad.len(),
        if bindings.touch { "on" } else { "off" }
    ));
    let button_names = match paths.data_file("input/button_names.toml") {
        Some(p) => match std::fs::read_to_string(&p)
            .map_err(|e| e.to_string())
            .and_then(|t| rc_pads::ButtonNames::parse(&t))
        {
            Ok(n) => n,
            Err(e) => {
                log.line(format!(
                    "ERROR in {}: {e}; prompts use plain names",
                    p.display()
                ));
                rc_pads::ButtonNames::default()
            }
        },
        None => {
            log.line("controls: no input/button_names.toml; prompts use plain names");
            rc_pads::ButtonNames::default()
        }
    };

    // Controllers: SDL if it starts (it reads gyros and knows every kind of
    // controller), otherwise Bevy's own gilrs.
    #[cfg(all(feature = "sdl", not(target_os = "android")))]
    let sdl = match rc_pads::sdl::SdlPads::open() {
        Ok(p) => {
            for n in &p.notes {
                log.line(n);
            }
            Some(p)
        }
        Err(e) => {
            log.line(format!("pads: {e}; using gilrs (no gyro)"));
            None
        }
    };
    #[cfg(not(all(feature = "sdl", not(target_os = "android"))))]
    let sdl: Option<()> = {
        log.line("pads: built without SDL; using gilrs (no gyro)");
        None
    };

    let theme = match paths.data_file("ui/theme.toml") {
        Some(p) => match std::fs::read_to_string(&p)
            .map_err(|e| e.to_string())
            .and_then(|t| theme::Theme::parse(&t))
        {
            Ok(t) => t,
            Err(e) => {
                log.line(format!(
                    "ERROR in {}: {e}; using the built-in look",
                    p.display()
                ));
                theme::Theme::default()
            }
        },
        None => theme::Theme::default(),
    };
    let music_plan = match paths.data_file("music/music.toml") {
        Some(p) => match std::fs::read_to_string(&p)
            .map_err(|e| e.to_string())
            .and_then(|t| music::MusicPlan::parse(&t))
        {
            Ok(m) => m,
            Err(e) => {
                log.line(format!("ERROR in {}: {e}; no music", p.display()));
                music::MusicPlan::default()
            }
        },
        None => {
            log.line("music: no music/music.toml; no music");
            music::MusicPlan::default()
        }
    };
    let (level_list, notes) = levels::load(&paths);
    for n in notes {
        log.line(n);
    }

    let mut app = App::new();
    let plugins = DefaultPlugins
        .set(WindowPlugin {
            primary_window: Some(Window {
                title: "Star Wars Republic Commando (Rust and Bevy)".into(),
                resolution: (settings.video.width, settings.video.height).into(),
                mode: display::window_plan(&settings.video, &display::Desktop::default()).0,
                present_mode: if settings.video.vsync {
                    PresentMode::AutoVsync
                } else {
                    PresentMode::AutoNoVsync
                },
                ..default()
            }),
            ..default()
        })
        .set(bevy::render::RenderPlugin {
            render_creation: display::wgpu_settings(&settings.video, &log).into(),
            ..default()
        });
    // SDL reads the controllers instead of gilrs; never both, or every
    // button would count twice.
    app.add_plugins(if sdl.is_some() {
        plugins.disable::<bevy::gilrs::GilrsPlugin>()
    } else {
        plugins
    })
    .add_plugins(CorePlugin)
    .insert_resource(ClearColor(Color::BLACK))
    .insert_resource(log)
    .insert_resource(paths)
    .insert_resource(rc_save::SaveFolder(save_folder))
    .insert_resource(profile)
    .insert_resource(menu::GamePathsFound(found.is_some()))
    .insert_resource(player::FieldOfView::from_settings(&settings))
    .insert_resource(input::LookSettings::from_settings(&settings))
    .insert_resource(settings.gyro.clone())
    .insert_resource(rc_squad_plugin::SquadOptions {
        auto_pull_maneuvers: settings.game.auto_pull_maneuvers,
    })
    .insert_resource(button_names)
    .insert_resource(bindings)
    .insert_resource(input::BaseBindings(base_bindings))
    .insert_resource(rebind::UserBindingsPath(user_bindings))
    .insert_resource(input::LogInput(log_input))
    .insert_resource(theme)
    .insert_resource(music_plan)
    .insert_resource(level_list)
    .insert_resource(settings)
    .insert_resource(SettingsPath(settings_path))
    .insert_resource(StartMap(map))
    .insert_resource(ExitAfter(frames))
    .add_plugins(rc_pads::PadsPlugin)
    .add_plugins((
        menu::MenuPlugin,
        display::DisplayPlugin,
        original_menu::OriginalMenuPlugin,
        original_pause::OriginalPausePlugin,
        hud::HudPlugin,
        original_hud::OriginalHudPlugin,
        music::MusicPlugin,
        player::PlayerPlugin,
        panini::PaniniViewPlugin,
        graphics::GraphicsOptionsPlugin,
        sound_options::SoundOptionsPlugin,
        subtitles::SubtitlesPlugin,
        helmet::HelmetPlugin,
        screenshot::ScreenshotPlugin,
    ))
    .add_systems(Startup, |mut commands: Commands| {
        // The camera for menus and the display; the 3D view has its own
        // (sky -1, player 0, arms 1, helmet 2).
        commands.spawn((
            Camera2d,
            Camera {
                order: 3,
                clear_color: ClearColorConfig::None,
                ..default()
            },
            IsDefaultUiCamera,
        ));
    })
    .add_systems(OnEnter(GameState::Boot), boot)
    .add_systems(
        Update,
        (
            log_states,
            menu::apply_settings,
            count_frames,
            menu_camera_clear,
        )
            .in_set(GameSet::Hud),
    );

    // PLUGINS FROM OTHER PARTS (see docs/PLUGINS.md).
    app.add_plugins(rc_level_plugin::LevelPlugin);
    app.add_plugins(rc_movers_plugin::MoversPlugin);
    app.add_plugins(rc_scripts_plugin::ScriptsPlugin);
    // Explosions, smoke and debris (the game's own effects).
    app.add_plugins(rc_effects_plugin::EffectsPlugin);
    app.add_plugins(rc_combat::CombatPlugin);
    app.add_plugins(rc_enemies::EnemiesPlugin);
    app.add_plugins(rc_squad_plugin::SquadPlugin);
    app.add_plugins(rc_turrets_plugin::TurretsPlugin);
    app.add_plugins(rc_cast::CastPlugin);
    app.add_plugins(rc_shadows::ShadowsPlugin);
    app.add_plugins(rc_save::SavePlugin);
    // The end-of-campaign debriefing screen (after the scripts part, which
    // asks for it).
    app.add_plugins(debriefing::DebriefingPlugin);
    app.add_plugins(hints::HintsPlugin);
    app.add_plugins(loading_screen::LoadingScreenPlugin);
    app.add_plugins(visor::GameVisorPlugin);
    app.add_plugins(cutscene::CutscenePlugin);
    app.add_plugins(objective_tracker::ObjectiveTrackerPlugin);
    app.add_plugins(title_card::TitleCardPlugin);
    app.configure_sets(
        Update,
        player::PlayerMoveSet.before(rc_squad_plugin::SquadSet),
    );
    app.configure_sets(
        Update,
        rc_scripts_plugin::ScriptSystems.after(player::PlayerMoveSet),
    );
    // The turret the player is on sets where the player is and looks
    // before the player's body moves.
    app.configure_sets(
        Update,
        rc_turrets_plugin::TurretSet.before(player::PlayerMoveSet),
    );
    // A mover the gunship carries (and what rides on it) goes where the
    // gunship holds it this frame.
    app.configure_sets(
        Update,
        rc_cast::CastView.before(rc_movers_plugin::MoverSystems),
    );
    // Use at a turret is the turret's, not a squad order.
    app.configure_sets(
        Update,
        rc_turrets_plugin::TurretUseSet
            .after(rc_scripts_plugin::ScriptSystems)
            .before(rc_squad_plugin::SquadSet),
    );

    #[cfg(all(feature = "sdl", not(target_os = "android")))]
    match sdl {
        Some(p) => rc_pads::sdl::add_to(&mut app, p),
        None => {
            app.insert_resource(rc_pads::PadReader::Gilrs);
        }
    }
    #[cfg(not(all(feature = "sdl", not(target_os = "android"))))]
    app.insert_resource(rc_pads::PadReader::Gilrs);

    // Changing a key (the controls page); the script uses it too.
    app.add_plugins(rebind::RebindPlugin);
    if use_script {
        // The self-test's checks expect all three squad mates with the
        // player from the start; the squad from the map is checked by
        // rc_squad_plugin's rejoin tests.
        app.insert_resource(rc_squad_plugin::SquadSpawnOverride::with_player());
        app.add_plugins(script::ScriptPlugin);
        // The scripted run has no real devices, but the controls page still
        // shows the keyboard's names.
        app.add_systems(
            Update,
            input::update_prompts
                .in_set(GameSet::Input)
                .after(rebind::RebindSet),
        );
    } else {
        app.add_plugins(input::DeviceInputPlugin);
    }
    app.insert_resource(bevy::render::error_handler::RenderErrorHandler(
        log_render_error,
    ));
    app.run()
}

/// Bevy quits on any error from the graphics card's driver layer (wgpu).
/// It still does, but the reason now goes into the log first, since the
/// terminal scrolls it away under the shutdown warnings.
fn log_render_error(
    error: &bevy::render::error_handler::RenderError,
    main_world: &mut World,
    _render_world: &mut World,
) -> bevy::render::error_handler::RenderErrorPolicy {
    if let Some(log) = main_world.get_resource::<GameLog>() {
        log.crash_line(format!(
            "CRASH: graphics error ({:?}), quitting: {}",
            error.ty, error.description
        ));
    }
    main_world.write_message(AppExit::error());
    bevy::render::error_handler::RenderErrorPolicy::StopRendering
}
