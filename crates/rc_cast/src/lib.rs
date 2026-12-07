//! rc_cast: the characters placed in a map that no other part owns. These
//! are the Kaminoans, young clones, clone troopers and Delta commandos of
//! the prologue, briefings and epilogue, the clones sitting in the
//! nursery (animated props), and troopers standing about in the missions.
//!
//! [`CastPlugin`] follows `docs/PLUGINS.md`:
//! - when a map loads (`OnEnter(GameState::Loading)`) it finds the cast
//!   (`read::find_cast`): every placed actor whose class comes from `Pawn`
//!   or `AnimProp`, apart from the classes `data/cast/cast.toml` leaves to
//!   other parts (enemies) and squad mates. Each wears its class's model
//!   from the game's files (`rc_model`, the class's default `Mesh` read
//!   from the game's script packages);
//! - each is spawned at the start of play with `ScriptTags` (its `Tag`
//!   and `AIScriptTag`, `follows_orders`), so the level scripts part sends
//!   it `CharacterOrder`s: walk or run to a point, go to the player, turn
//!   to the player, wait for the player, play one of its own animations,
//!   wait for it to end, teleport, hide, go away. It answers with
//!   `CharacterOrderDone` when the script waits;
//! - it moves in straight lines, without collision or falling (cutscene
//!   walks are short and on clear floors), and is posed on the CPU each
//!   frame like the squad.
//!
//! Characters whose class has `Health` (the clone troopers standing about
//! in the missions) can be hurt and die (`rc_combat`'s `Health` and
//! `Hittable`): as engine.u's `Pawn.Died`, death triggers the map's
//! `Event` for the character, stops it moving and plays its `Death`
//! animation (the level's own script carries on: see `follow_orders`); the
//! body goes after `RagdollLifeSpan` seconds unless `bSaveMyCorpse`.
//! The original throws many deaths into a ragdoll instead (all deaths
//! by explosion); there are no ragdolls here yet. The cast doesn't fight
//! and isn't kept in save files (the cutscene maps have no checkpoints).
//! Characters with a patrol of animations (the flying gunships and
//! fighters) follow it as the original's AI does (see [`patrol`]), and the
//! gunships and fighters that pawn factories make are made here when their
//! factory is switched on (`read::factory_vehicles`).
//! Everything it does is logged with the prefix `cast:`.

pub mod patrol;
pub mod read;

use bevy::asset::RenderAssetUsages;
use bevy::camera::visibility::NoFrustumCulling;
use bevy::mesh::{Indices, PrimitiveTopology};
use bevy::prelude::*;
use bevy::render::render_resource::{Extent3d, TextureDimension, TextureFormat};
use patrol::{PatrolRun, Step};
use rc_anim::Clip;
use rc_combat::{Died, Health, Hittable};
use rc_game_core::units::{to_bevy, to_unreal, UU_PER_UNIT};
use rc_game_core::{
    playing, BaseCarried, CharacterAct, CharacterOrder, CharacterOrderDone, CurrentLevel, GameLog,
    GamePaths, GameSet, GameState, Passenger, Player, PlayerCamera, RaiseEvent, Riding,
    ScriptEvent, ScriptTags,
};
use rc_model::NotifyTrigger;
use rc_model::{Model, ModelSpec};
use read::{CastFile, CastMember, Kind, Life};
use std::collections::HashMap;
use std::sync::Arc;

const PART: &str = "cast";
const CAST_FILE: &str = "cast/cast.toml";
/// Close enough to a point to have arrived, Unreal units.
const ARRIVED: f32 = 8.0;
/// Turning speed, radians a second (Pawn RotationRate yaw 20000 a second,
/// as the droids).
const TURN_RATE: f32 = 20000.0 * std::f32::consts::TAU / 65536.0;

pub struct CastPlugin;

impl Plugin for CastPlugin {
    fn build(&self, app: &mut App) {
        // Holograms in the cast (the prologue's rifles and advisor) shimmer.
        app.add_plugins(rc_hologram::HologramPlugin);
        app.init_resource::<CastCache>()
            .init_resource::<CastPlan>()
            .add_message::<CharacterOrder>()
            .add_message::<BaseCarried>()
            .add_message::<CharacterOrderDone>()
            .add_message::<ScriptEvent>()
            .add_message::<RaiseEvent>()
            .add_systems(OnEnter(GameState::Loading), load_cast)
            .add_systems(
                Update,
                (
                    spawn_cast.run_if(playing),
                    factories.run_if(playing),
                    // Orders and level events are taken even while play is
                    // paused: those sent in the frame a pause begins (the
                    // briefing's gunship passengers, sent as the title card
                    // pauses play) would otherwise be lost unread.
                    follow_orders,
                    trigger_props,
                    move_cast.run_if(playing),
                    patrols.run_if(playing),
                    die.run_if(playing),
                )
                    .chain()
                    .in_set(GameSet::Simulate)
                    .run_if(in_state(GameState::InGame)),
            )
            .add_systems(
                Update,
                (place_cast, animate_cast, carry_riders)
                    .chain()
                    .in_set(GameSet::View)
                    .in_set(CastView)
                    .run_if(in_state(GameState::InGame)),
            );
    }
}

fn log_line(log: &Option<Res<GameLog>>, line: impl AsRef<str>) {
    let line = format!("{PART}: {}", line.as_ref());
    match log {
        Some(l) => l.line(line),
        None => println!("{line}"),
    }
}

/// What lasts from one map to the next: the game's classes, where each
/// mesh is, and the models read so far.
#[derive(Resource, Default)]
pub struct CastCache {
    classes: Option<Arc<rc_package::class_library::ClassLibrary>>,
    /// The weapon classes, for the models characters hold.
    weapon_classes: Option<Result<Arc<rc_effects::projectile::ClassPackages>, String>>,
    /// Held weapon models by weapon class (lower case); `None`: not drawn.
    weapons: HashMap<String, Option<Arc<HeldModel>>>,
    meshes: Option<Arc<HashMap<String, (String, String)>>>,
    models: HashMap<String, Result<Arc<Model>, String>>,
}

/// The current map's cast, waiting to be spawned.
#[derive(Resource, Default)]
pub struct CastPlan {
    pub members: Vec<(CastMember, Option<Arc<Model>>)>,
    /// Held weapon models by weapon class (lower case).
    pub weapons: HashMap<String, Arc<HeldModel>>,
    pub settings: Option<Arc<CastFile>>,
    pub spawned: bool,
    /// Actors others ride on (see [`read::bases`]).
    pub bases: HashMap<String, ([f32; 3], f32)>,
    /// Members a factory makes that have been made (by index).
    pub made: Vec<usize>,
    /// gameplay.u's `AnimNotify_ShakeView` defaults, for what a shake
    /// notify in an animation leaves unset.
    pub shake_defaults: rc_model::NotifyShake,
}

pub use rc_effects_plugin::held::{HeldModel, WEAPON_BONE};

/// Where cast members are drawn and what they carry is worked out (in
/// [`GameSet::View`]). The player's camera comes after it, so a player
/// riding a moving gunship sees from where the gunship is this frame.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub struct CastView;

/// Read the model for weapon class `weapon`, once per game.
fn held_model(
    cache: &mut CastCache,
    game_data: &std::path::Path,
    weapon: &str,
    log: &Option<Res<GameLog>>,
) -> Option<Arc<HeldModel>> {
    let key = weapon.to_ascii_lowercase();
    if let Some(m) = cache.weapons.get(&key) {
        return m.clone();
    }
    let classes = cache
        .weapon_classes
        .get_or_insert_with(|| rc_effects::projectile::ClassPackages::open(game_data).map(Arc::new))
        .clone();
    let made = classes.and_then(|c| HeldModel::load(&c, game_data, weapon));
    let out = match made {
        Ok(m) => {
            log_line(log, m.describe());
            Some(Arc::new(m))
        }
        Err(e) => {
            log_line(log, format!("held weapon {weapon} not drawn: {e}"));
            None
        }
    };
    cache.weapons.insert(key, out.clone());
    out
}

/// The settings file, or the built-in one (logged why).
fn settings(paths: Option<&GamePaths>, log: &Option<Res<GameLog>>) -> CastFile {
    let Some(file) = paths.and_then(|p| p.data_file(CAST_FILE)) else {
        log_line(log, format!("no {CAST_FILE}; built-in values"));
        return CastFile::default();
    };
    match std::fs::read_to_string(&file)
        .map_err(|e| e.to_string())
        .and_then(|t| toml::from_str::<CastFile>(&t).map_err(|e| e.to_string()))
    {
        Ok(f) => {
            log_line(log, format!("settings from {}", file.display()));
            f
        }
        Err(e) => {
            log_line(
                log,
                format!("ERROR in {}: {e}; built-in values used", file.display()),
            );
            CastFile::default()
        }
    }
}

fn load_cast(
    mut plan: ResMut<CastPlan>,
    mut cache: ResMut<CastCache>,
    level: Option<Res<CurrentLevel>>,
    paths: Option<Res<GamePaths>>,
    log: Option<Res<GameLog>>,
) {
    *plan = CastPlan::default();
    let (Some(level), Some(paths)) = (level, paths) else {
        return;
    };
    let Some(map) = level.map.as_deref() else {
        return;
    };
    let file = settings(Some(&paths), &log);
    let game_data = paths.game_data();
    if cache.classes.is_none() {
        let (lib, notes) = read::class_library(&game_data);
        for n in notes {
            log_line(&log, n);
        }
        cache.classes = Some(Arc::new(lib));
    }
    if cache.meshes.is_none() {
        let dir = rc_game_core::paths::resolve(&game_data, "Animations");
        let (index, notes) = read::mesh_index(&dir);
        for n in notes {
            log_line(&log, n);
        }
        log_line(
            &log,
            format!("{} character meshes in the animation packages", index.len()),
        );
        cache.meshes = Some(Arc::new(index));
    }
    let path = paths.map_path(map);
    let read = std::fs::read(&path)
        .map_err(|e| e.to_string())
        .and_then(|d| {
            let pkg = rc_package::Package::parse(&d).map_err(|e| e.to_string())?;
            let level = rc_level::actors::read_level(&pkg, &d).map_err(|e| e.to_string())?;
            let scripts = rc_level::scripts::read(&pkg, &d, &level);
            let skins = read::map_skins(&pkg, &d, &scripts.actors);
            let places = rc_level::scripts::places(&pkg, &d, &level);
            Ok((scripts, skins, read::places(&places)))
        });
    let (scripts, map_skins, places) = match read {
        Ok(s) => s,
        Err(e) => {
            log_line(&log, format!("can't read {}: {e}; no cast", path.display()));
            return;
        }
    };
    let (Some(lib), Some(meshes)) = (cache.classes.clone(), cache.meshes.clone()) else {
        return;
    };
    let (mut members, notes) =
        read::find_cast(&scripts.actors, &lib, &meshes, &file, &map_skins, &places);
    plan.bases = read::bases(&scripts.actors);
    plan.shake_defaults = shake_defaults(&lib);
    for n in notes {
        log_line(&log, n);
    }
    // Gunships and fighters that pawn factories make.
    let mut notes = Vec::new();
    let made = read::factory_vehicles(&scripts.actors, &lib, &mut notes);
    let (made_actors, factory_tags): (Vec<_>, Vec<_>) = made.into_iter().unzip();
    let (made_members, more) =
        read::find_cast(&made_actors, &lib, &meshes, &file, &HashMap::new(), &places);
    for n in notes.into_iter().chain(more) {
        log_line(&log, n);
    }
    for mut m in made_members {
        let i = made_actors.iter().position(|a| a.obj.name == m.name);
        m.made_by = i.map(|i| factory_tags[i].clone());
        log_line(
            &log,
            format!(
                "{} ({}) is made when {} is switched on",
                m.name,
                m.class,
                m.made_by.as_deref().unwrap_or("?")
            ),
        );
        members.push(m);
    }
    let mut list = Vec::new();
    for m in members {
        let key = format!("{}|{}|{:?}", m.package, m.mesh, m.skins);
        let model = cache
            .models
            .entry(key)
            .or_insert_with(|| {
                let spec = ModelSpec {
                    package: m.package.clone(),
                    mesh: m.mesh.clone(),
                    skins: m.skins.clone(),
                    keep_sets: true,
                    ..Default::default()
                };
                match Model::load(&|rel| paths.game_file(rel), &spec) {
                    Ok((model, notes)) => {
                        for n in notes
                            .iter()
                            .filter(|n| n.starts_with("mesh ") || n.contains("no picture"))
                        {
                            log_line(&log, n);
                        }
                        Ok(Arc::new(model))
                    }
                    Err(e) => {
                        log_line(&log, format!("{} not read: {e}", m.mesh));
                        Err(e)
                    }
                }
            })
            .as_ref()
            .ok()
            .cloned();
        log_line(
            &log,
            format!(
                "{} ({}) at ({:.0}, {:.0}, {:.0}) facing {:.0} deg: {} from {}{}{}{}{}{}",
                m.name,
                m.class,
                m.location[0],
                m.location[1],
                m.location[2],
                m.yaw.to_degrees(),
                m.mesh,
                m.package,
                m.script
                    .as_ref()
                    .map(|s| format!(", follows {s}"))
                    .unwrap_or_default(),
                if m.tag != m.class {
                    format!(", tag {}", m.tag)
                } else {
                    String::new()
                },
                if m.hidden { ", hidden" } else { "" },
                match &m.patrol {
                    Some(p) => format!(
                        ", patrols {} ({:?}{})",
                        p.points
                            .iter()
                            .map(|s| format!(
                                "{} x{} then {}",
                                s.anim.as_deref().unwrap_or("-"),
                                s.loops.max(1),
                                s.event.as_deref().unwrap_or("-")
                            ))
                            .collect::<Vec<_>>()
                            .join("; "),
                        p.mode,
                        if m.shutdown {
                            ", switched off until triggered"
                        } else {
                            ""
                        }
                    ),
                    None => String::new(),
                },
                if m.skins.is_empty() {
                    String::new()
                } else {
                    format!(
                        ", skins {}",
                        m.skins
                            .iter()
                            .map(|s| s.as_deref().unwrap_or("-"))
                            .collect::<Vec<_>>()
                            .join(" ")
                    )
                }
            ),
        );
        if let Some(w) = &m.weapon {
            if model.is_some() {
                if let Some(h) = held_model(&mut cache, &game_data, w, &log) {
                    plan.weapons.insert(w.to_ascii_lowercase(), h);
                }
            }
        }
        list.push((m, model));
    }
    log_line(&log, format!("{} in the cast of {map}", list.len()));
    plan.members = list;
    plan.settings = Some(Arc::new(file));
}

/// What a cast member is doing for its script.
#[derive(Debug, Clone, PartialEq)]
enum Goal {
    Stand,
    MoveTo {
        to: [f32; 3],
        walk: bool,
        face: Option<f32>,
        /// Walks the floor (`PHYS_Walking` with the level's solids): its
        /// height follows the ground and the end point's height is not
        /// taken. Patrols move this way; script moves end on the point.
        on_floor: bool,
    },
    MoveToPlayer {
        tolerance: f32,
    },
    TurnToPlayer,
    WaitForPlayer {
        distance: f32,
        since: f32,
    },
    AnimEnd,
}

/// An animation a script plays.
#[derive(Debug, Clone)]
struct Scripted {
    clip: Clip,
    looping: bool,
}

/// One cast member in play.
#[derive(Component)]
pub struct Cast {
    pub name: String,
    pub class: String,
    /// Unreal units (see [`CastMember::location`]).
    pub location: [f32; 3],
    half_height: f32,
    pub yaw: f32,
    run_speed: f32,
    walk_speed: f32,
    goal: Goal,
    /// The script action waiting for this one to finish.
    waiting: Option<(String, usize)>,
    scripted: Option<Scripted>,
    moving: Option<bool>,
    look: Option<Look>,
    time: f32,
    /// Props: the name level events must have to trigger it, and what it
    /// plays then (`AnimTriggered`, looping or not).
    tag: String,
    trigger: Option<(String, bool)>,
    /// How it can die (see [`Life`]); `None` can't be hurt.
    life: Option<Life>,
    /// When it died (`time`), once dead.
    died_at: Option<f32>,
    /// Its patrol, when it has one (see [`patrol`]).
    patrol: Option<PatrolRun>,
    /// `CollisionRadius`, Unreal units (for walking the floor).
    radius: f32,
    /// A `BriefingGunship`'s `BriefingAnim`, played when a level event
    /// triggers it.
    briefing_anim: Option<String>,
    /// What it carries on its bones (a `BriefingGunship`'s passengers).
    riders: Vec<Rider>,
    /// Where each rider's actor is this frame, in the world (Bevy units):
    /// its `Location` and turn (set by `animate_cast`).
    carrying: Vec<(Passenger, Vec3, Quat)>,
    /// Where it is while it rides another's bone: the world place of its
    /// model's own origin and its turn (worked out by `carry_riders`).
    ride: Option<Transform>,
    /// A character (a `Pawn`): its animations can move it (see
    /// [`RootStart`]).
    pawn: bool,
    /// While a root-motion animation moves it: where that started.
    root: Option<RootStart>,
}

/// Where a root-motion animation started moving a character, as
/// engine.dll keeps it (read locally, nothing copied): every `Pawn`'s
/// physics (`APawn::startNewPhysics`, and `APawn::performPhysics` with no
/// physics at all) first tries `physRootMotion`, which moves the actor
/// whenever its whole-body channel plays a sequence, not looping, at a
/// rate other than 0, that is marked as root motion, on a mesh whose
/// first bone is `Move` (`USkeletalMeshInstance::GetMoveCoords`). The
/// actor's place and turn are then the move bone's now, taken back through
/// the move bone's at the start and on through the actor's place and turn
/// at the start (`PostInitAnim` keeps `MoveStart⁻¹ × LocalToWorld`; the
/// actor goes to `MoveNow × that`). The briefing gunship's `GEO01fly` is
/// marked: it carries the ship and its passengers down the launch shaft
/// and out over the battle.
#[derive(Debug, Clone)]
struct RootStart {
    clip: String,
    /// The actor's `Location` (Unreal units) and yaw when it started.
    location: [f32; 3],
    yaw: f32,
    /// The move bone's place in the mesh at the start frame.
    start: rc_anim::math::Transform,
}

/// Where a [`RootStart`] has the actor now that the move bone is at
/// `now`: its `Location` and yaw. The move bone's turn is followed about
/// the up axis only, as cast members only turn that way (`GEO01fly`'s move
/// bone never turns). `scale` is the actor's `DrawScale`
/// (`LocalToWorld` scales the travel; the mesh's own scale doesn't).
fn root_moved(r: &RootStart, now: &rc_anim::math::Transform, scale: f32) -> ([f32; 3], f32) {
    let rel = r.start.inverse().then(now);
    let fwd = rel.rot.rotate([1.0, 0.0, 0.0]);
    let turn = fwd[1].atan2(fwd[0]);
    let (sy, cy) = r.yaw.sin_cos();
    let d = rel.pos.map(|v| v * scale);
    (
        [
            r.location[0] + d[0] * cy - d[1] * sy,
            r.location[1] + d[0] * sy + d[1] * cy,
            r.location[2] + d[2],
        ],
        r.yaw + turn,
    )
}

/// One passenger on a bone (ctcharacters.u's `BriefingGunship.AttachPassenger`).
#[derive(Debug, Clone)]
struct Rider {
    passenger: Passenger,
    bone: String,
    /// `LocationOffset`: Unreal units along the bone's own axes.
    offset: [f32; 3],
    /// `RotationOffset`: Unreal pitch, yaw and roll.
    rotation: [i32; 3],
}

impl Cast {
    /// It has died.
    pub fn is_dead(&self) -> bool {
        self.died_at.is_some()
    }

    /// What its death triggers (the map's `Event` for it), if it can die.
    pub fn death_event(&self) -> Option<&str> {
        self.life.as_ref().and_then(|l| l.event.as_deref())
    }

    /// It is following a patrol that hasn't ended.
    pub fn patrolling(&self) -> bool {
        self.patrol
            .as_ref()
            .is_some_and(|p| !p.asleep && !p.ended())
    }

    /// The animation a script or its death plays, if any.
    pub fn playing(&self) -> Option<&str> {
        self.scripted.as_ref().map(|s| s.clip.name.as_str())
    }

    /// The weapon class whose model it holds, when one is drawn.
    pub fn held_weapon(&self) -> Option<&str> {
        self.look
            .as_ref()
            .and_then(|l| l.weapon.as_ref())
            .map(|(_, h)| h.info.weapon.as_str())
    }

    /// The original's `AnimProp.Trigger`: stop `AnimTriggered` if it is
    /// playing, else start it. What happened, for the log.
    fn trigger(&mut self) -> Option<String> {
        let (anim, looping) = self.trigger.clone()?;
        let look = self.look.as_ref()?;
        let on = self
            .scripted
            .as_ref()
            .is_some_and(|s| s.clip.name.eq_ignore_ascii_case(&anim));
        if on {
            self.scripted = None;
            return Some(format!("stops {anim}"));
        }
        let Some(clip) = look.model.named_clip(&anim) else {
            return Some(format!("has no animation {anim}"));
        };
        self.scripted = Some(Scripted { clip, looping });
        Some(format!("plays {anim}"))
    }
}

/// The model and the animations it plays on its own.
struct Look {
    model: Arc<Model>,
    pieces: Vec<(usize, Handle<Mesh>)>,
    /// The held weapon's entity (moved to the weapon bone each pose) and
    /// its model.
    weapon: Option<(Entity, Arc<HeldModel>)>,
    idle: Option<Clip>,
    walk: Option<Clip>,
    run: Option<Clip>,
    /// The clip playing (`None`: the model's own pose) and the frame.
    playing: Option<String>,
    frame: f32,
    posed_once: bool,
    /// Drawn as the original draws it in the game: the bones hanging from
    /// the model's move bone don't follow it (see `Model::posed_in_game`).
    /// Off for a member whose physics is root motion, which the original
    /// moves to the move bone's place: drawing the move bone's travel
    /// shows the same, as the port doesn't move it.
    in_game: bool,
    /// Where the model's pieces sit in the member's own space (dropped
    /// for a model drawn from its origin, and scaled): bone frames are in
    /// the pieces' space.
    holder: Transform,
}

/// Where the held weapon's model goes for bones placed at `local`, in the
/// body's own space: on the weapon bone, as the original's `AttachToBone`
/// (`None` when the model has no such bone). The static mesh's points are
/// Unreal's X, Z, Y (see `rc_effects_plugin::static_mesh`), in Unreal units.
fn weapon_transform(
    model: &Model,
    local: &[rc_anim::math::Transform],
    held: &HeldModel,
    in_game: bool,
) -> Option<Transform> {
    let frame = if in_game {
        model.bone_frame_in_game(local, WEAPON_BONE)
    } else {
        model.bone_frame(local, WEAPON_BONE)
    };
    frame.map(|f| held.on_bone(f))
}

fn first_clip(model: &Model, names: &[String]) -> Option<Clip> {
    names.iter().find_map(|n| model.named_clip(n))
}

type CastAssets<'a> = (
    ResMut<'a, Assets<Mesh>>,
    ResMut<'a, Assets<StandardMaterial>>,
    ResMut<'a, Assets<Image>>,
);

fn spawn_cast(
    mut commands: Commands,
    mut plan: ResMut<CastPlan>,
    meshes: Option<ResMut<Assets<Mesh>>>,
    materials: Option<ResMut<Assets<StandardMaterial>>>,
    images: Option<ResMut<Assets<Image>>>,
    log: Option<Res<GameLog>>,
) {
    if plan.spawned {
        return;
    }
    plan.spawned = true;
    let Some(file) = plan.settings.clone() else {
        return;
    };
    let mut assets = match (meshes, materials, images) {
        (Some(a), Some(b), Some(c)) => Some((a, b, c)),
        _ => None,
    };
    let mut drawn = 0;
    let mut placed = 0;
    for (i, (m, model)) in plan.members.iter().enumerate() {
        if m.made_by.is_some() {
            continue; // made later, by its factory
        }
        placed += 1;
        if spawn_member(
            &mut commands,
            &plan,
            i,
            m,
            model.as_ref(),
            &file,
            assets.as_mut(),
        ) {
            drawn += 1;
        }
    }
    if !plan.members.is_empty() {
        log_line(
            &log,
            format!("{placed} cast members in the level, {drawn} drawn with their models"),
        );
    }
}

/// Pawn factories that make cast members (the flying gunships and
/// fighters) make theirs when an event with the factory's tag switches
/// them on. Each makes one (capacity 1): later events do nothing.
fn factories(
    mut commands: Commands,
    mut plan: ResMut<CastPlan>,
    mut events: MessageReader<ScriptEvent>,
    meshes: Option<ResMut<Assets<Mesh>>>,
    materials: Option<ResMut<Assets<StandardMaterial>>>,
    images: Option<ResMut<Assets<Image>>>,
    log: Option<Res<GameLog>>,
) {
    let names: Vec<ScriptEvent> = events.read().cloned().collect();
    if names.is_empty() {
        return;
    }
    let Some(file) = plan.settings.clone() else {
        return;
    };
    let mut assets = match (meshes, materials, images) {
        (Some(a), Some(b), Some(c)) => Some((a, b, c)),
        _ => None,
    };
    let mut now = Vec::new();
    for e in &names {
        for (i, (m, _)) in plan.members.iter().enumerate() {
            if m.made_by
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case(&e.name))
                && !plan.made.contains(&i)
                && !now.contains(&i)
            {
                log_line(
                    &log,
                    format!(
                        "{} switched on by {} ({}): makes {} ({}) at ({:.0}, {:.0}, {:.0})",
                        e.name,
                        e.name,
                        e.by,
                        m.name,
                        m.class,
                        m.location[0],
                        m.location[1],
                        m.location[2]
                    ),
                );
                now.push(i);
            }
        }
    }
    for i in now {
        plan.made.push(i);
        let (m, model) = &plan.members[i];
        spawn_member(
            &mut commands,
            &plan,
            i,
            m,
            model.as_ref(),
            &file,
            assets.as_mut(),
        );
    }
}

/// Spawn one cast member; whether it is drawn with its model.
fn spawn_member(
    commands: &mut Commands,
    plan: &CastPlan,
    index: usize,
    m: &CastMember,
    model: Option<&Arc<Model>>,
    file: &CastFile,
    assets: Option<&mut CastAssets>,
) -> bool {
    let feet = [m.location[0], m.location[1], m.location[2] - m.half_height];
    let mut e = commands.spawn((
        Transform::from_translation(to_bevy(rc_movement::Vec3::new(feet[0], feet[1], feet[2])))
            .with_rotation(Quat::from_rotation_y(-m.yaw)),
        if m.hidden {
            Visibility::Hidden
        } else {
            Visibility::Inherited
        },
        ScriptTags {
            tag: Some(m.tag.clone()),
            script: m.script.clone(),
            follows_orders: true,
        },
        DespawnOnExit(GameState::InGame),
        Name::new(format!("cast {}", m.name)),
    ));
    if let Some(l) = &m.life {
        // The hit cylinder's middle is the map place: the body stands
        // `half_height` below it (0 for one drawn from its origin).
        e.insert((
            Health::new(l.health),
            Hittable {
                radius: l.radius,
                half_height: l.half_height,
                center_up: m.half_height,
            },
        ));
    }
    if m.shadow {
        e.insert(rc_shadows::CastsShadow {
            middle: m.half_height / UU_PER_UNIT,
        });
    }
    let look = match (model, assets) {
        (Some(model), Some((meshes, materials, images))) => {
            let mut look = spawn_pieces(
                model.clone(),
                m,
                file.ambient,
                file.light_scale,
                m.weapon
                    .as_ref()
                    .and_then(|w| plan.weapons.get(&w.to_ascii_lowercase())),
                &mut e,
                meshes,
                materials,
                images,
            );
            look.idle = m
                .prop_anim
                .as_ref()
                .and_then(|(a, _)| model.named_clip(a))
                .or_else(|| first_clip(model, &file.idle));
            look.walk = first_clip(model, &file.walk);
            look.run = first_clip(model, &file.run);
            Some(look)
        }
        _ => None,
    };
    let drawn = look.is_some();
    e.insert(Cast {
        name: m.name.clone(),
        class: m.class.clone(),
        location: m.location,
        half_height: m.half_height,
        yaw: m.yaw,
        run_speed: m.ground_speed,
        walk_speed: m.ground_speed * file.walk_speed_ratio,
        goal: Goal::Stand,
        waiting: None,
        scripted: None,
        moving: None,
        look,
        time: 0.0,
        tag: m.tag.clone(),
        trigger: m.prop_trigger.clone(),
        life: m.life.clone(),
        died_at: None,
        patrol: m.patrol.clone().map(|p| {
            let mut run = PatrolRun::new(p, m.shutdown, index as u32 + 1);
            run.can_run = m.can_run;
            run
        }),
        radius: m.radius,
        briefing_anim: m.briefing_anim.clone(),
        riders: Vec::new(),
        carrying: Vec::new(),
        ride: None,
        pawn: m.kind == Kind::Pawn,
        root: None,
    });
    drawn
}

/// The model's meshes as children of the cast member.
fn spawn_pieces(
    model: Arc<Model>,
    m: &CastMember,
    ambient: f32,
    light_scale: f32,
    held: Option<&Arc<HeldModel>>,
    parent: &mut EntityCommands,
    meshes: &mut Assets<Mesh>,
    materials: &mut Assets<StandardMaterial>,
    images: &mut Assets<Image>,
) -> Look {
    let in_game = !m.root_motion;
    let points = if in_game {
        model.posed_in_game(&model.skeleton.local)
    } else {
        model.posed_local(&model.skeleton.local)
    };
    let normals = model.normals(&points);
    let a = ambient.max(0.0);
    let mut pieces = Vec::new();
    let mut weapon = None;
    // A prop's origin is where the map put it, and so is a character's
    // whose class turns `bAlignBottom` off (the gunship); any other
    // character stands on its feet (the model is lifted to the floor, see
    // rc_model).
    let drop = match m.kind {
        Kind::Pawn if m.align_bottom => 0.0,
        _ => -model.lift / UU_PER_UNIT,
    } * m.scale;
    let holder_at = Transform {
        translation: Vec3::new(0.0, drop, 0.0),
        // The model faces the game's forward (+X, Bevy +X once
        // converted), as the cast member's yaw expects.
        rotation: Quat::IDENTITY,
        scale: Vec3::splat(m.scale),
    };
    parent.with_children(|p| {
        let mut holder = p.spawn((holder_at, Visibility::default()));
        holder.with_children(|c| {
            for (i, s) in model.sections.iter().enumerate() {
                let (pos, nrm) = model.section_attributes(s, &points, &normals);
                let mut mesh = Mesh::new(
                    PrimitiveTopology::TriangleList,
                    RenderAssetUsages::default(),
                );
                mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, pos);
                mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, nrm);
                mesh.insert_attribute(Mesh::ATTRIBUTE_UV_0, model.section_uvs(s));
                mesh.insert_indices(Indices::U32(s.indices.clone()));
                let handle = meshes.add(mesh);
                let texture = s.skin.as_ref().map(|k| {
                    images.add(Image::new(
                        Extent3d {
                            width: k.image.width as u32,
                            height: k.image.height as u32,
                            depth_or_array_layers: 1,
                        },
                        TextureDimension::D2,
                        k.image.pixels.clone(),
                        TextureFormat::Rgba8UnormSrgb,
                        RenderAssetUsages::RENDER_WORLD,
                    ))
                });
                // Holograms (the prologue's hologram rifles and advisor)
                // glow by themselves: unlit, added to what's behind them,
                // seen from both sides.
                let material = if s.skin.as_ref().is_some_and(|k| k.hologram) {
                    materials.add(StandardMaterial {
                        base_color_texture: texture,
                        unlit: true,
                        alpha_mode: AlphaMode::Add,
                        double_sided: true,
                        cull_mode: None,
                        ..default()
                    })
                } else {
                    // As for the squad: the level's light is baked into its
                    // surfaces and the scene has no ambient light, so give the
                    // character a steady share of its own colour.
                    materials.add(StandardMaterial {
                        base_color: if texture.is_some() {
                            Color::WHITE
                        } else {
                            Color::srgb(0.6, 0.6, 0.6)
                        },
                        emissive: LinearRgba::rgb(a, a, a)
                            * if texture.is_some() { 1.0 } else { 0.3 },
                        emissive_texture: texture.clone(),
                        base_color_texture: texture,
                        perceptual_roughness: 0.7,
                        alpha_mode: if s.skin.as_ref().is_some_and(|k| k.cutout) {
                            AlphaMode::Mask(0.5)
                        } else {
                            AlphaMode::Opaque
                        },
                        ..default()
                    })
                };
                let mut piece = c.spawn((
                    Mesh3d(handle.clone()),
                    MeshMaterial3d(material),
                    NoFrustumCulling,
                ));
                // rc_hologram swaps in the shimmering, flickering look.
                if s.skin.as_ref().is_some_and(|k| k.hologram) {
                    piece.insert(rc_hologram::Hologram { pivot: Vec3::ZERO });
                } else {
                    // Drawn by the level's light where it stands, as the
                    // squad and the droids are (the original lights
                    // characters by where they are, not at one level).
                    piece.insert(rc_game_core::LitByPlace {
                        target: rc_game_core::LightTarget::Emissive,
                        own: 0.0,
                        scale: light_scale,
                        height: 1.0,
                        made_at: a.powf(1.0 / 2.2),
                    });
                }
                pieces.push((i, handle));
            }
            // The weapon it holds, hung on its weapon bone (placed again
            // each time the body is posed).
            if let Some(h) = held {
                let at = weapon_transform(&model, &model.skeleton.local, h, in_game);
                let w = h.spawn(c, at, meshes, materials, images, a, light_scale);
                weapon = Some((w, h.clone()));
            }
        });
    });
    Look {
        model,
        pieces,
        weapon,
        idle: None,
        walk: None,
        run: None,
        playing: None,
        frame: 0.0,
        posed_once: false,
        in_game,
        holder: holder_at,
    }
}

fn done_msg(w: &mut MessageWriter<CharacterOrderDone>, waiting: Option<(String, usize)>) {
    if let Some((script, index)) = waiting {
        w.write(CharacterOrderDone { script, index });
    }
}

/// Take the scripts' orders for the cast.
fn follow_orders(
    mut orders: MessageReader<CharacterOrder>,
    mut done: MessageWriter<CharacterOrderDone>,
    mut cast: Query<(&mut Cast, &mut Visibility)>,
    player: Query<Entity, With<Player>>,
    plan: Res<CastPlan>,
    mut commands: Commands,
    log: Option<Res<GameLog>>,
) {
    // Passengers taken off a bone, set free after the orders.
    let mut freed: Vec<Passenger> = Vec::new();
    for o in orders.read() {
        let Ok((mut c, mut vis)) = cast.get_mut(o.target) else {
            continue; // not one of ours
        };
        let at = format!("t={:.2} {} ({} #{})", c.time, c.name, o.script, o.index);
        // A dead character doesn't move or act (engine.u's
        // `Controller.PawnDied` destroys an AI's controller): only actions
        // on the body itself (hide it, take it away) still apply, and a
        // script waiting on it stays waiting. The level's sequence itself
        // carries on past the character's death: geo_01a's Mikey's own
        // sequence kills him and then sends MikeyMegaForce, and the ramp
        // troopers' sequences wait for their own death event and then
        // play a line.
        if c.is_dead() && !matches!(o.act, CharacterAct::Hidden(_) | CharacterAct::Remove) {
            log_line(&log, format!("{at} is dead; ignores {:?}", o.act));
            continue;
        }
        // A new order replaces one the script stopped waiting for.
        c.waiting = None;
        let mut finished = false;
        match &o.act {
            CharacterAct::MoveTo { to, walk, face } => {
                let d = dist2d(c.location, *to);
                log_line(
                    &log,
                    format!(
                        "{at} {} to ({:.0}, {:.0}, {:.0}), {d:.0} uu away",
                        if *walk { "walks" } else { "runs" },
                        to[0],
                        to[1],
                        to[2]
                    ),
                );
                c.scripted = None;
                c.goal = Goal::MoveTo {
                    to: *to,
                    walk: *walk,
                    face: *face,
                    on_floor: false,
                };
            }
            CharacterAct::MoveToPlayer { tolerance } => {
                log_line(
                    &log,
                    format!("{at} goes to the player (within {tolerance:.0} uu)"),
                );
                c.scripted = None;
                c.goal = Goal::MoveToPlayer {
                    tolerance: *tolerance,
                };
            }
            CharacterAct::TurnToPlayer => {
                log_line(&log, format!("{at} turns to the player"));
                c.goal = Goal::TurnToPlayer;
            }
            CharacterAct::WaitForPlayer { distance } => {
                log_line(
                    &log,
                    format!("{at} waits for the player within {distance:.0} uu"),
                );
                c.goal = Goal::WaitForPlayer {
                    distance: *distance,
                    since: c.time,
                };
            }
            CharacterAct::PlayAnim { name, looping } => {
                let clip = c.look.as_ref().and_then(|l| l.model.named_clip(name));
                match clip {
                    Some(clip) => {
                        let secs = clip.num_frames / clip.rate.max(1.0);
                        log_line(
                            &log,
                            format!(
                                "{at} plays {name} ({secs:.2} s{})",
                                if *looping { ", looping" } else { "" }
                            ),
                        );
                        c.scripted = Some(Scripted {
                            clip,
                            looping: *looping,
                        });
                        if let Some(l) = c.look.as_mut() {
                            l.playing = None;
                        }
                        if *looping {
                            finished = true;
                        } else {
                            c.goal = Goal::AnimEnd;
                        }
                    }
                    None => {
                        log_line(
                            &log,
                            format!(
                                "{at} has no animation {name} in its sets{}; skipped",
                                if c.look.is_none() { " (no model)" } else { "" }
                            ),
                        );
                        finished = true;
                    }
                }
            }
            CharacterAct::WaitForAnimEnd => {
                if c.scripted.as_ref().is_some_and(|s| !s.looping) {
                    c.goal = Goal::AnimEnd;
                } else {
                    finished = true;
                }
            }
            CharacterAct::Teleport { to, yaw } => {
                log_line(
                    &log,
                    format!(
                        "{at} teleported to ({:.0}, {:.0}, {:.0})",
                        to[0], to[1], to[2]
                    ),
                );
                c.location = *to;
                c.yaw = *yaw;
                c.goal = Goal::Stand;
                finished = true;
            }
            CharacterAct::Hidden(h) => {
                *vis = if *h {
                    Visibility::Hidden
                } else {
                    Visibility::Inherited
                };
                log_line(
                    &log,
                    format!("{at} {}", if *h { "hidden" } else { "shown" }),
                );
                finished = true;
            }
            CharacterAct::Remove => {
                log_line(&log, format!("{at} removed"));
                commands.entity(o.target).despawn();
                finished = true;
            }
            CharacterAct::AttachPassenger {
                passenger,
                bone,
                offset,
                rotation,
                attach,
            } => {
                finished = true;
                // ctcharacters.u's `ACTION_AttachToGunship` acts only when
                // the script's own pawn is a `BriefingGunship`.
                if !c.class.eq_ignore_ascii_case(read::BRIEFING_GUNSHIP) {
                    log_line(
                        &log,
                        format!(
                            "{at} is a {}, not a BriefingGunship: AttachToGunship does nothing",
                            c.class
                        ),
                    );
                } else if !*attach {
                    c.riders.retain(|r| r.passenger != *passenger);
                    freed.push(passenger.clone());
                    log_line(&log, format!("{at} lets go of {passenger:?}"));
                } else if bone.is_empty() {
                    // `AttachPassenger` needs a bone.
                    log_line(
                        &log,
                        format!("{at}: no AttachBone; {passenger:?} not attached"),
                    );
                } else if let Some(t) = unknown_base(passenger, &plan.bases) {
                    log_line(
                        &log,
                        format!("{at}: nothing tagged {t} in this map carries anything; nothing carried"),
                    );
                } else if !c
                    .look
                    .as_ref()
                    .is_some_and(|l| l.model.skeleton.find(bone).is_some())
                {
                    log_line(
                        &log,
                        format!(
                            "{at} has no bone {bone} (or no model); {passenger:?} not attached"
                        ),
                    );
                } else {
                    log_line(
                        &log,
                        format!(
                            "{at} carries {passenger:?} on bone {bone}, offset ({:.0}, {:.0}, {:.0}), turned (pitch {}, yaw {}, roll {})",
                            offset[0], offset[1], offset[2], rotation[0], rotation[1], rotation[2]
                        ),
                    );
                    c.riders.retain(|r| r.passenger != *passenger);
                    c.riders.push(Rider {
                        passenger: passenger.clone(),
                        bone: bone.clone(),
                        offset: *offset,
                        rotation: *rotation,
                    });
                }
            }
        }
        if o.waits {
            if finished {
                done.write(CharacterOrderDone {
                    script: o.script.clone(),
                    index: o.index,
                });
            } else {
                c.waiting = Some((o.script.clone(), o.index));
            }
        }
    }
    // As `DetachPassenger`: the body walks again where it is, and the
    // player's view is its own again.
    for p in freed {
        match p {
            Passenger::Player => {
                for e in &player {
                    commands.entity(e).remove::<Riding>();
                }
            }
            Passenger::Character(e) => {
                if let Ok((mut c, _)) = cast.get_mut(e) {
                    c.ride = None;
                }
            }
            // What rides on it stays where it was let go.
            Passenger::Base(_) => {}
        }
    }
}

/// The tag of a [`Passenger::Base`] that nothing rides on (or that isn't
/// in the map), for the log; `None` for every other passenger.
fn unknown_base(p: &Passenger, bases: &HashMap<String, ([f32; 3], f32)>) -> Option<String> {
    match p {
        Passenger::Base(t) if !bases.contains_key(&t.to_ascii_lowercase()) => Some(t.clone()),
        _ => None,
    }
}

/// A turn in Bevy's axes as Unreal's pitch, yaw and roll (65536 a turn),
/// read off the turned axes as engine.u's `Rotator` builds them (forward
/// `(cp cy, cp sy, sp)`; right's height `-sr cp`, up's `cr cp`). Unreal's
/// X, Y, Z are Bevy's X, Z, Y.
fn unreal_rotator(q: Quat) -> [f32; 3] {
    let ue = |v: Vec3| Vec3::new(v.x, v.z, v.y);
    let x = ue(q * Vec3::X);
    let y = ue(q * Vec3::Z);
    let z = ue(q * Vec3::Y);
    let k = 65536.0 / std::f32::consts::TAU;
    [
        x.z.clamp(-1.0, 1.0).asin() * k,
        x.y.atan2(x.x) * k,
        (-y.z).atan2(z.z) * k,
    ]
}

fn dist2d(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt()
}

/// Turn `yaw` toward `want` by at most `step`.
fn turn_toward(yaw: f32, want: f32, step: f32) -> f32 {
    use std::f32::consts::{PI, TAU};
    let d = (want - yaw + PI).rem_euclid(TAU) - PI;
    yaw + d.clamp(-step, step)
}

/// How far a walking body looks up and down for the floor each step,
/// Unreal units (engine.dll's walking physics steps up to `MaxStepHeight`;
/// a walker crossing open ground moves a few units a frame, so this only
/// needs to cover the ground's rise and fall over one step).
const FLOOR_REACH: f32 = 200.0;

/// Where the middle of a walking body of `radius` and `half_height` (its
/// collision cylinder, taken as a box as `rc_movement` does) rests on the
/// floor under `at`: its new height, or `None` when it starts inside a
/// solid or no floor is within reach.
fn floor_under(
    world: &(dyn rc_movement::World + Send + Sync),
    at: [f32; 3],
    radius: f32,
    half_height: f32,
) -> Option<f32> {
    let extent = rc_movement::Vec3::new(radius, radius, half_height);
    let top = at[2] + FLOOR_REACH;
    let bottom = at[2] - FLOOR_REACH;
    let start = rc_movement::Vec3::new(at[0], at[1], top);
    let end = rc_movement::Vec3::new(at[0], at[1], bottom);
    match world.sweep(extent, start, end) {
        Some(h) if !h.start_solid => Some(top + (bottom - top) * h.time),
        _ => None,
    }
}

/// gameplay.u's `AnimNotify_ShakeView` class defaults (`ShakeRadius`
/// 500, ...), every value filled in.
fn shake_defaults(lib: &rc_package::class_library::ClassLibrary) -> rc_model::NotifyShake {
    use rc_package::class_library::DefaultValue;
    let d = lib.defaults("AnimNotify_ShakeView");
    let three = |n: &str| match d.get(n).map(|e| &e.value) {
        Some(DefaultValue::Raw(b)) if b.len() >= 12 => {
            Some([0, 4, 8].map(|i| [b[i], b[i + 1], b[i + 2], b[i + 3]]))
        }
        _ => None,
    };
    rc_model::NotifyShake {
        radius: d.number("ShakeRadius"),
        mag: three("ShakeMag").map(|v| v.map(f32::from_le_bytes)),
        rotation_mag: three("ShakeRotationMag").map(|v| v.map(i32::from_le_bytes)),
        in_time: d.number("InTime"),
        sustain_time: d.number("SustainTime"),
        out_time: d.number("OutTime"),
        frequency: d.number("Frequency"),
    }
}

/// gameplay.u's `AnimNotify_ShakeView.NotifyScript`: the player's view
/// shakes when they are within `ShakeRadius` of the actor playing the
/// animation, scaled by their distance over the radius (as the script
/// has it: the shake grows toward the edge of the radius, and is nothing
/// right at the actor). `distance` is from the player's pawn to the actor,
/// Unreal units. `None` when the player is too far.
fn notify_shake_view(
    n: &rc_model::NotifyShake,
    d: &rc_model::NotifyShake,
    distance: f32,
    by: String,
) -> Option<rc_game_core::ShakeView> {
    let radius = n.radius.or(d.radius).unwrap_or(0.0);
    if distance > radius {
        return None;
    }
    let f = distance / radius;
    let mag = n.mag.or(d.mag).unwrap_or([0.0; 3]);
    let rot = n.rotation_mag.or(d.rotation_mag).unwrap_or([0; 3]);
    Some(rc_game_core::ShakeView {
        in_time: n.in_time.or(d.in_time).unwrap_or(0.0),
        sustain_time: n.sustain_time.or(d.sustain_time).unwrap_or(0.0),
        out_time: n.out_time.or(d.out_time).unwrap_or(0.0),
        offset: mag.map(|m| m * f),
        // `ShakeView(..., ShakeRotationMag.Yaw * F, ShakeRotationMag.Pitch * F, ...)`.
        yaw_mag: rot[1] as f32 * f,
        pitch_mag: rot[0] as f32 * f,
        frequency: n.frequency.or(d.frequency).unwrap_or(0.0),
        by,
    })
}

/// Walk, run, turn and wait as the scripts asked.
fn move_cast(
    time: Res<Time>,
    plan: Res<CastPlan>,
    mut cast: Query<&mut Cast>,
    player: Query<&Transform, With<Player>>,
    mut done: MessageWriter<CharacterOrderDone>,
    collision: Option<Res<rc_game_core::LevelCollision>>,
    log: Option<Res<GameLog>>,
) {
    let dt = time.delta_secs();
    let limit = plan
        .settings
        .as_ref()
        .map_or(20.0, |s| s.wait_for_player_limit);
    let player = player.single().ok().map(|t| {
        let p = to_unreal(t.translation);
        [p.x, p.y, p.z]
    });
    for mut c in &mut cast {
        c.time += dt;
        let c = &mut *c;
        c.moving = None;
        let goal = c.goal.clone();
        let mut finished = false;
        // Toward a point: (point, walk, stop within, face at the end).
        // One carried on a bone has no physics of its own (`SetPhysics(PHYS_None)`).
        let target = match &goal {
            _ if c.ride.is_some() => None,
            Goal::MoveTo { to, walk, face, .. } => Some((*to, *walk, ARRIVED, *face)),
            Goal::MoveToPlayer { tolerance } => {
                player.map(|p| (p, false, tolerance.max(ARRIVED), None))
            }
            _ => None,
        };
        if let Some((to, walk, within, face)) = target {
            let d = dist2d(c.location, to);
            let speed = if walk { c.walk_speed } else { c.run_speed };
            if d <= within || speed <= 0.0 {
                if let Some(f) = face {
                    c.yaw = f;
                }
                // A character walking to a point ends on it, height and all
                // (the original's pawn would have walked the floor there).
                match goal {
                    Goal::MoveTo { on_floor: true, .. } => {
                        c.location[0] = to[0];
                        c.location[1] = to[1];
                    }
                    Goal::MoveTo { .. } => c.location = to,
                    _ => {}
                }
                finished = true;
            } else {
                let step = (speed * dt).min(d);
                let k = step / d;
                let dz = to[2] - c.location[2];
                c.location[0] += (to[0] - c.location[0]) * k;
                c.location[1] += (to[1] - c.location[1]) * k;
                let on_floor = matches!(goal, Goal::MoveTo { on_floor: true, .. });
                match collision.as_ref().filter(|_| on_floor) {
                    Some(w) => {
                        if let Some(z) = floor_under(&*w.0, c.location, c.radius, c.half_height) {
                            c.location[2] = z;
                        }
                    }
                    None => c.location[2] += dz * k,
                }
                let want = (to[1] - c.location[1]).atan2(to[0] - c.location[0]);
                c.yaw = turn_toward(c.yaw, want, TURN_RATE * dt * 2.0);
                c.moving = Some(walk);
            }
        }
        match &goal {
            Goal::TurnToPlayer => match player {
                Some(p) => {
                    let want = (p[1] - c.location[1]).atan2(p[0] - c.location[0]);
                    c.yaw = turn_toward(c.yaw, want, TURN_RATE * dt);
                    if (turn_toward(c.yaw, want, 0.01) - c.yaw).abs() < 0.01 {
                        finished = true;
                    }
                }
                None => finished = true,
            },
            Goal::WaitForPlayer { distance, since } => {
                let near = player.is_some_and(|p| {
                    let d = c
                        .location
                        .iter()
                        .zip(p)
                        .map(|(a, b)| (a - b).powi(2))
                        .sum::<f32>();
                    d.sqrt() <= *distance
                });
                if near {
                    finished = true;
                } else if limit > 0.0 && c.time - since > limit {
                    log_line(
                        &log,
                        format!(
                            "t={:.2} {}: the player didn't come within {distance:.0} uu in {limit:.0} s; carrying on",
                            c.time, c.name
                        ),
                    );
                    finished = true;
                }
            }
            Goal::AnimEnd => {
                let ended = match (&c.scripted, &c.look) {
                    (Some(s), Some(l)) => {
                        !s.looping
                            && l.playing.as_deref() == Some(&*s.clip.name)
                            && l.frame >= (s.clip.num_frames - 1.0).max(0.0)
                    }
                    _ => true,
                };
                if ended {
                    finished = true;
                }
            }
            _ => {}
        }
        if finished && goal != Goal::Stand {
            c.goal = Goal::Stand;
            done_msg(&mut done, c.waiting.take());
        }
    }
}

/// Patrols (see [`patrol`]): a switched-off one wakes when an event named
/// by its tag comes; a running one waits, plays its stops' animations and
/// sends their events as the original's AI does.
fn patrols(
    time: Res<Time>,
    mut events: MessageReader<ScriptEvent>,
    mut cast: Query<&mut Cast>,
    mut raise: MessageWriter<RaiseEvent>,
    log: Option<Res<GameLog>>,
) {
    let dt = time.delta_secs();
    let names: Vec<ScriptEvent> = events.read().cloned().collect();
    for mut c in &mut cast {
        let c = &mut *c;
        if c.died_at.is_some() {
            continue;
        }
        let Some(run) = c.patrol.as_mut() else {
            continue;
        };
        if run.asleep {
            if let Some(e) = names.iter().find(|e| e.name.eq_ignore_ascii_case(&c.tag)) {
                log_line(
                    &log,
                    format!(
                        "t={:.2} {} triggered by {} ({}): wakes and starts its patrol",
                        c.time, c.name, e.name, e.by
                    ),
                );
                run.start();
            }
            continue;
        }
        if run.ended() {
            continue;
        }
        // Up to a few goals a frame, so a stop with nothing to do doesn't
        // cost a frame each.
        for _ in 0..8 {
            match run.goals.front().cloned() {
                Some(Step::Goto { to, walk }) => {
                    if !run.started {
                        run.started = true;
                        log_line(
                            &log,
                            format!(
                                "t={:.2} {} patrol {} to ({:.0}, {:.0}, {:.0}), {:.0} uu away",
                                c.time,
                                c.name,
                                if walk { "walks" } else { "runs" },
                                to[0],
                                to[1],
                                to[2],
                                dist2d(c.location, to)
                            ),
                        );
                        c.scripted = None;
                        c.goal = Goal::MoveTo {
                            to,
                            walk,
                            face: None,
                            on_floor: true,
                        };
                        break;
                    }
                    // `move_cast` sets it standing once it is there (or a
                    // script sent it elsewhere).
                    if matches!(c.goal, Goal::MoveTo { on_floor: true, .. }) {
                        break;
                    }
                    run.goal_done();
                }
                Some(Step::TurnTo(want)) => {
                    c.yaw = turn_toward(c.yaw, want, TURN_RATE * dt);
                    if (turn_toward(c.yaw, want, 0.01) - c.yaw).abs() >= 0.01 {
                        break;
                    }
                    run.goal_done();
                }
                Some(Step::Wait(secs)) => {
                    run.waited += dt;
                    if run.waited + 1e-6 < secs {
                        break;
                    }
                    run.goal_done();
                }
                Some(Step::Anim(name)) => {
                    if !run.started {
                        run.started = true;
                        let clip = c.look.as_ref().and_then(|l| l.model.named_clip(&name));
                        match clip {
                            Some(clip) => {
                                let secs = clip.num_frames / clip.rate.max(1.0);
                                log_line(
                                    &log,
                                    format!(
                                        "t={:.2} {} patrol plays {name} ({secs:.2} s)",
                                        c.time, c.name
                                    ),
                                );
                                c.scripted = Some(Scripted {
                                    clip,
                                    looping: false,
                                });
                                if let Some(l) = c.look.as_mut() {
                                    l.playing = None;
                                }
                                break;
                            }
                            None => {
                                log_line(
                                    &log,
                                    format!(
                                        "t={:.2} {} has no animation {name}{}; patrol goes on",
                                        c.time,
                                        c.name,
                                        if c.look.is_none() { " (no model)" } else { "" }
                                    ),
                                );
                                run.goal_done();
                                continue;
                            }
                        }
                    }
                    let ended = match (&c.scripted, &c.look) {
                        (Some(s), Some(l)) => {
                            s.clip.name.eq_ignore_ascii_case(&name)
                                && l.playing.as_deref() == Some(&*s.clip.name)
                                && l.frame >= (s.clip.num_frames - 1.0).max(0.0)
                        }
                        // Something else took over the animation.
                        _ => true,
                    };
                    if !ended {
                        break;
                    }
                    run.goal_done();
                }
                None => {
                    let next = run.advance();
                    if let Some(name) = next.event {
                        log_line(
                            &log,
                            format!("t={:.2} {} patrol stop done: sends {name}", c.time, c.name),
                        );
                        raise.write(RaiseEvent {
                            name,
                            by: format!("{} patrol", c.name),
                        });
                    }
                    if next.invulnerable {
                        log_line(
                            &log,
                            format!(
                                "t={:.2} {}: patrol stop makes it invulnerable (not done here)",
                                c.time, c.name
                            ),
                        );
                    }
                    if next.ended {
                        log_line(&log, format!("t={:.2} {} patrol ends", c.time, c.name));
                        break;
                    }
                }
            }
        }
    }
}

/// Characters whose health ran out die as engine.u's `Pawn.Died` and
/// `PlayDying`: the map's `Event` for them is triggered, they stop, and
/// they play `Death` (`PlayDyingAnim`, for a character not on a turret or
/// flying) and hold its last frame. The body is taken away
/// `RagdollLifeSpan` seconds later (`LifeSpan`), unless kept.
fn die(
    mut commands: Commands,
    mut died: MessageReader<Died>,
    mut cast: Query<(Entity, &mut Cast)>,
    names: Query<&Name>,
    mut raise: MessageWriter<RaiseEvent>,
    log: Option<Res<GameLog>>,
) {
    for d in died.read() {
        let Ok((_, mut c)) = cast.get_mut(d.entity) else {
            continue; // not one of ours
        };
        if c.is_dead() {
            continue;
        }
        let c = &mut *c;
        c.died_at = Some(c.time);
        c.goal = Goal::Stand;
        c.waiting = None;
        c.moving = None;
        let by = d
            .killer
            .and_then(|k| names.get(k).ok())
            .map_or_else(|| "no one (script or level)".to_string(), |n| n.to_string());
        // The original's `TryToRagdoll` throws the body into a ragdoll
        // when it has no `Death` animation, and sometimes when it has
        // (each damage type's `RagdollOnDeathProbability`).
        let death = c.look.as_ref().and_then(|l| l.model.named_clip("Death"));
        let how = match death {
            Some(clip) => {
                let secs = clip.num_frames / clip.rate.max(1.0);
                c.scripted = Some(Scripted {
                    clip,
                    looping: false,
                });
                if let Some(l) = c.look.as_mut() {
                    l.playing = None;
                }
                format!("plays Death ({secs:.2} s)")
            }
            None => {
                c.scripted = None;
                "has no Death animation (the original would throw it into a ragdoll; none here yet)"
                    .to_string()
            }
        };
        let event = c.life.as_ref().and_then(|l| l.event.clone());
        log_line(
            &log,
            format!(
                "t={:.2} {} dies, killed by {by}: {how}{}",
                c.time,
                c.name,
                event
                    .as_ref()
                    .map_or(String::new(), |e| format!(", triggers {e}"))
            ),
        );
        if let Some(name) = event {
            raise.write(RaiseEvent {
                name,
                by: format!("{} died", c.name),
            });
        }
    }
    for (e, c) in &cast {
        let (Some(at), Some(keep)) = (c.died_at, c.life.as_ref().and_then(|l| l.corpse_time))
        else {
            continue;
        };
        if c.time - at >= keep {
            log_line(
                &log,
                format!("t={:.2} {}'s body goes after {keep:.0} s", c.time, c.name),
            );
            commands.entity(e).despawn();
        }
    }
}

/// Put each cast member's body where it is.
fn place_cast(mut cast: Query<(&Cast, &mut Transform)>) {
    for (c, mut t) in &mut cast {
        if let Some(r) = c.ride {
            if t.translation != r.translation || t.rotation != r.rotation {
                t.translation = r.translation;
                t.rotation = r.rotation;
            }
            continue;
        }
        let feet =
            rc_movement::Vec3::new(c.location[0], c.location[1], c.location[2] - c.half_height);
        let want =
            Transform::from_translation(to_bevy(feet)).with_rotation(Quat::from_rotation_y(-c.yaw));
        if t.translation != want.translation || t.rotation != want.rotation {
            t.translation = want.translation;
            t.rotation = want.rotation;
        }
    }
}

/// Level events trigger the props tagged with their name (`AnimProp`'s
/// `Trigger`): the scripts send `HoloProjector` and the projector plays
/// its throw.
fn trigger_props(
    mut events: MessageReader<ScriptEvent>,
    mut cast: Query<&mut Cast>,
    log: Option<Res<GameLog>>,
) {
    for e in events.read() {
        for mut c in &mut cast {
            if !c.tag.eq_ignore_ascii_case(&e.name) {
                continue;
            }
            // ctcharacters.u's `BriefingGunship.Trigger`: play its
            // `BriefingAnim` if it has it.
            if let Some(anim) = c.briefing_anim.clone() {
                let clip = c.look.as_ref().and_then(|l| l.model.named_clip(&anim));
                let what = match clip {
                    Some(clip) => {
                        let secs = clip.num_frames / clip.rate.max(1.0);
                        c.scripted = Some(Scripted {
                            clip,
                            looping: false,
                        });
                        if let Some(l) = c.look.as_mut() {
                            l.playing = None;
                        }
                        format!("plays {anim} ({secs:.2} s)")
                    }
                    None => format!("has no animation {anim}; nothing played"),
                };
                log_line(
                    &log,
                    format!(
                        "t={:.2} {} triggered by {} ({}): {what}",
                        c.time, c.name, e.name, e.by
                    ),
                );
                continue;
            }
            if c.trigger.is_none() {
                continue;
            }
            if let Some(what) = c.trigger() {
                log_line(
                    &log,
                    format!(
                        "t={:.2} {} triggered by {} ({}): {what}",
                        c.time, c.name, e.name, e.by
                    ),
                );
            }
        }
    }
}

/// Play each cast member's animation and pose its meshes. Only those
/// near the player are posed (`pose_distance`): the cutscene maps hold
/// many rooms, and the player sees one at a time.
fn animate_cast(
    time: Res<Time>,
    plan: Res<CastPlan>,
    mut cast: Query<(Entity, &mut Cast, &InheritedVisibility, &mut Transform)>,
    mut held: Query<&mut Transform, Without<Cast>>,
    player: Query<&GlobalTransform, With<PlayerCamera>>,
    pawn_at: Query<&GlobalTransform, With<Player>>,
    meshes: Option<ResMut<Assets<Mesh>>>,
    mut raise: MessageWriter<RaiseEvent>,
    mut shake: MessageWriter<rc_game_core::ShakeView>,
    log: Option<Res<GameLog>>,
) {
    let player_at = pawn_at.single().ok().map(|t| {
        let p = to_unreal(t.translation());
        [p.x, p.y, p.z]
    });
    let Some(mut meshes) = meshes else {
        return;
    };
    let dt = time.delta_secs();
    let reach = plan.settings.as_ref().map_or(4000.0, |s| s.pose_distance) / UU_PER_UNIT;
    let eye = player.single().ok().map(|t| t.translation());
    // Props whose animation triggers them again (`TriggerSelf`).
    let mut again = Vec::new();
    // Held weapons to put on their bones.
    let mut weapons_moved = Vec::new();
    for (entity, mut c, shown, mut at) in &mut cast {
        let name_of = c.name.clone();
        let patrolling = c.patrolling();
        let Cast {
            scripted,
            moving,
            look,
            riders,
            carrying,
            location,
            yaw,
            half_height,
            pawn,
            root,
            ride,
            time: now,
            ..
        } = &mut *c;
        carrying.clear();
        let Some(look) = look.as_mut() else {
            continue;
        };
        let (clip, looping) = match (scripted.as_ref(), *moving) {
            (_, Some(true)) => (look.walk.as_ref(), true),
            (_, Some(false)) => (look.run.as_ref(), true),
            (Some(s), None) => (Some(&s.clip), s.looping),
            (None, None) => (look.idle.as_ref(), true),
        };
        let same = match (clip, &look.playing) {
            (Some(k), Some(p)) => k.name == *p,
            (None, None) => true,
            _ => false,
        };
        // The stretches of the clip passed this frame (0 to 1 through
        // it), for the events its notifies send.
        let mut passed: Vec<(f32, f32)> = Vec::new();
        if !same {
            look.playing = clip.map(|k| k.name.clone());
            look.frame = 0.0;
            passed.push((-1.0, 0.0));
        } else if let Some(k) = clip {
            let n = k.num_frames.max(1.0);
            let before = look.frame;
            let ahead = before + dt * k.rate;
            look.frame = if looping {
                ahead.rem_euclid(n)
            } else {
                ahead.min(n - 1.0)
            };
            if looping && ahead >= n {
                passed.push((before / n, 1.0));
                passed.push((-1.0, look.frame / n));
            } else if !looping && look.frame >= n - 1.0 {
                // The last frame shows the end: notifies at the very end
                // go off too, once.
                if before < n - 1.0 {
                    passed.push((before / n, 1.0));
                }
            } else {
                passed.push((before / n, look.frame / n));
            }
        }
        let mut self_trigger = false;
        if let Some(k) = clip {
            for (from, to) in passed {
                for t in look.model.triggers_between(&k.name, from, to) {
                    match t {
                        NotifyTrigger::Event(name) => {
                            log_line(
                                &log,
                                format!("{} animation {} sends event {name}", name_of, k.name),
                            );
                            raise.write(RaiseEvent {
                                name,
                                by: format!("{name_of} animation"),
                            });
                        }
                        NotifyTrigger::SelfTrigger => self_trigger = true,
                    }
                }
                for n in look.model.shakes_between(&k.name, from, to) {
                    let Some(p) = player_at else {
                        continue;
                    };
                    let d = location
                        .iter()
                        .zip(p)
                        .map(|(a, b)| (a - b).powi(2))
                        .sum::<f32>()
                        .sqrt();
                    let by = format!("{name_of} animation {}", k.name);
                    match notify_shake_view(&n, &plan.shake_defaults, d, by) {
                        Some(s) => {
                            log_line(
                                &log,
                                format!(
                                    "{name_of} animation {} shakes the view ({d:.0} uu from the player): {s:?}",
                                    k.name
                                ),
                            );
                            shake.write(s);
                        }
                        None => log_line(
                            &log,
                            format!(
                                "{name_of} animation {} shake: the player is {d:.0} uu away, outside its radius",
                                k.name
                            ),
                        ),
                    }
                }
            }
        }
        if self_trigger {
            again.push(entity);
        }
        // A character's root-motion animation moves it (see [`RootStart`]).
        // Only one drawn as the game draws it: one whose physics is
        // already root motion shows the travel in its pose instead.
        let mv = rc_anim::move_bone(&look.model.skeleton.names);
        let rooted = match clip {
            Some(k) if *pawn && look.in_game && ride.is_none() && mv.is_some() => {
                k.root_motion && !looping && k.rate != 0.0
            }
            _ => false,
        };
        match clip.filter(|_| rooted) {
            Some(k) => {
                let move_at = |f: f32| k.sample(&look.model.skeleton, f)[0];
                if root.as_ref().is_none_or(|r| r.clip != k.name || !same) {
                    *root = Some(RootStart {
                        clip: k.name.clone(),
                        location: *location,
                        yaw: *yaw,
                        start: move_at(look.frame),
                    });
                    log_line(
                        &log,
                        format!(
                            "t={now:.2} {name_of}'s animation {} moves it along its move bone (root motion) from ({:.0}, {:.0}, {:.0})",
                            k.name, location[0], location[1], location[2]
                        ),
                    );
                }
                if let Some(r) = root.as_ref() {
                    let (l, y) = root_moved(r, &move_at(look.frame), look.holder.scale.x);
                    *location = l;
                    *yaw = y;
                    // Placed now, as `place_cast` would next frame, so its
                    // passengers ride where it is drawn.
                    let feet = rc_movement::Vec3::new(l[0], l[1], l[2] - *half_height);
                    at.translation = to_bevy(feet);
                    at.rotation = Quat::from_rotation_y(-y);
                }
            }
            None => {
                if let Some(r) = root.take() {
                    log_line(
                        &log,
                        format!(
                            "t={now:.2} {name_of}'s animation {} stops moving it, at ({:.0}, {:.0}, {:.0})",
                            r.clip, location[0], location[1], location[2]
                        ),
                    );
                }
            }
        }
        // Hidden or far away ones aren't posed; a still pose only once.
        // A patrolling flyer is always posed: its flight carries it far
        // from where it stands (the original moves it with its flight).
        let far =
            reach > 0.0 && !patrolling && eye.is_some_and(|e| e.distance(at.translation) > reach);
        let skip = !shown.get() || (far && look.posed_once) || (clip.is_none() && look.posed_once);
        // One carrying passengers is always worked out: they follow its
        // bones even when it isn't drawn.
        if skip && riders.is_empty() {
            continue;
        }
        let local = match clip {
            Some(k) => look.model.local_clip(k, look.frame),
            None => look.model.skeleton.local.clone(),
        };
        for r in riders.iter() {
            let frame = if look.in_game {
                look.model.bone_frame_in_game(&local, &r.bone)
            } else {
                look.model.bone_frame(&local, &r.bone)
            };
            if let Some(f) = frame {
                let (p, q) = carried_at(&at, &look.holder, f, r.offset, r.rotation);
                carrying.push((r.passenger.clone(), p, q));
            }
        }
        if skip {
            continue;
        }
        look.posed_once = true;
        if let Some((w, h)) = &look.weapon {
            if let Some(t) = weapon_transform(&look.model, &local, h, look.in_game) {
                weapons_moved.push((*w, t));
            }
        }
        let points = if look.in_game {
            look.model.posed_in_game(&local)
        } else {
            look.model.posed_local(&local)
        };
        let normals = look.model.normals(&points);
        for (section, handle) in &look.pieces {
            let (pos, nrm) =
                look.model
                    .section_attributes(&look.model.sections[*section], &points, &normals);
            if let Some(mut m) = meshes.get_mut(handle) {
                m.insert_attribute(Mesh::ATTRIBUTE_POSITION, pos);
                m.insert_attribute(Mesh::ATTRIBUTE_NORMAL, nrm);
            }
        }
    }
    for (w, t) in weapons_moved {
        if let Ok(mut at) = held.get_mut(w) {
            *at = t;
        }
    }
    for e in again {
        if let Ok((_, mut c, _, _)) = cast.get_mut(e) {
            if let Some(what) = c.trigger() {
                log_line(
                    &log,
                    format!("{} animation triggers itself: {what}", c.name),
                );
            }
        }
    }
}

/// Unreal's rotation matrix for a rotator (pitch, yaw, roll; 65536 a
/// turn): its rows are where the turned X, Y and Z axes point (UE2's
/// `FRotationMatrix`).
fn rotator_axes(r: [i32; 3]) -> [[f32; 3]; 3] {
    let a = |v: i32| v as f32 * std::f32::consts::TAU / 65536.0;
    let (sp, cp) = a(r[0]).sin_cos();
    let (sy, cy) = a(r[1]).sin_cos();
    let (sr, cr) = a(r[2]).sin_cos();
    [
        [cp * cy, cp * sy, sp],
        [sr * sp * cy - cr * sy, sr * sp * sy + cr * cy, -sr * cp],
        [-(cr * sp * cy + sr * sy), cy * sr - cr * sp * sy, cr * cp],
    ]
}

/// Where a passenger hung on a bone is, as the engine places an actor
/// attached to a bone (Engine.dll `AActor::UpdateAttachments`, read
/// locally: the passenger's place and turn are `RelativeLocation` and
/// `RelativeRotation` taken through the bone's coordinates). `member` is
/// the carrier's place, `holder` where its model's pieces sit, `frame`
/// the bone's origin and axes in the pieces' space (one Unreal unit
/// each). The passenger's `Location` in the world (Bevy units) and its
/// turn (Bevy axes: the turn that takes the game's forward, Bevy +X, to
/// its forward).
fn carried_at(
    member: &Transform,
    holder: &Transform,
    frame: [[f32; 3]; 4],
    offset: [f32; 3],
    rotation: [i32; 3],
) -> (Vec3, Quat) {
    let [o, x, y, z] = frame.map(Vec3::from);
    let at = member.transform_point(
        holder.translation + holder.scale * (o + x * offset[0] + y * offset[1] + z * offset[2]),
    );
    let r = rotator_axes(rotation);
    let axis = |row: [f32; 3]| member.rotation * (x * row[0] + y * row[1] + z * row[2]);
    // Unreal's X (forward) and Z (up) are Bevy's X and Y; its Y is Bevy's Z.
    let forward = axis(r[0]).normalize_or_zero();
    let up = axis(r[2]);
    let up = (up - forward * forward.dot(up)).normalize_or_zero();
    let q = Quat::from_mat3(&Mat3::from_cols(forward, up, forward.cross(up)));
    (at, q)
}

/// Move what the briefing gunships carry: the player (its [`Riding`]) and
/// cast members on their bones. When nothing carries the player any more
/// (the gunship is gone), its view is its own again.
fn carry_riders(
    mut commands: Commands,
    mut cast: Query<(&mut Cast, &mut Transform)>,
    player: Query<(Entity, Option<&Riding>), With<Player>>,
    plan: Res<CastPlan>,
    mut carried: MessageWriter<BaseCarried>,
    mut told: Local<std::collections::HashSet<String>>,
    log: Option<Res<GameLog>>,
) {
    let mut moves = Vec::new();
    for (c, _) in &cast {
        for (p, at, q) in &c.carrying {
            moves.push((c.name.clone(), p.clone(), *at, *q));
        }
    }
    let mut player_carried = false;
    for (base, p, at, q) in moves {
        let u = to_unreal(at);
        match p {
            Passenger::Player => {
                player_carried = true;
                let Ok((e, now)) = player.single() else {
                    continue;
                };
                let r = Riding {
                    base: base.clone(),
                    centre: [u.x, u.y, u.z],
                    rotation: q,
                };
                if now != Some(&r) {
                    if now.is_none() {
                        let f = q * Vec3::X;
                        log_line(
                            &log,
                            format!(
                                "the player rides {base}: body at ({:.0}, {:.0}, {:.0}), facing {:.0} deg",
                                u.x,
                                u.y,
                                u.z,
                                f.z.atan2(f.x).to_degrees()
                            ),
                        );
                    }
                    commands.entity(e).insert(r);
                }
            }
            Passenger::Character(e) => {
                let Ok((mut c, mut placed)) = cast.get_mut(e) else {
                    continue;
                };
                // Drawn from its model's own origin (`bAlignBottom` off).
                let up = c.look.as_ref().map_or(Vec3::ZERO, |l| {
                    l.holder.translation
                        + l.holder.scale * Vec3::new(0.0, l.model.lift / UU_PER_UNIT, 0.0)
                });
                if c.ride.is_none() {
                    log_line(
                        &log,
                        format!(
                            "{} rides {base} at ({:.0}, {:.0}, {:.0})",
                            c.name, u.x, u.y, u.z
                        ),
                    );
                }
                let ride = Transform::from_translation(at - q * up).with_rotation(q);
                // Placed now too (not only by `place_cast` next frame): a
                // flying gunship moves hundreds of units a frame, and a
                // frame late its passengers would trail outside it.
                placed.translation = ride.translation;
                placed.rotation = ride.rotation;
                c.ride = Some(ride);
                c.location = [u.x, u.y, u.z];
                let f = q * Vec3::X;
                c.yaw = f.z.atan2(f.x);
            }
            Passenger::Base(tag) => {
                if !plan.bases.contains_key(&tag.to_ascii_lowercase()) {
                    continue;
                }
                let rotation = unreal_rotator(q);
                if told.insert(tag.to_ascii_lowercase()) {
                    log_line(
                        &log,
                        format!(
                            "{tag} rides {base} at ({:.0}, {:.0}, {:.0}) turned ({:.0}, {:.0}, {:.0}); what rides on it (AttachTag {tag}) goes along",
                            u.x, u.y, u.z, rotation[0], rotation[1], rotation[2]
                        ),
                    );
                }
                carried.write(BaseCarried {
                    tag,
                    location: [u.x, u.y, u.z],
                    rotation,
                });
            }
        }
    }
    if !player_carried {
        if let Ok((e, Some(_))) = player.single() {
            commands.entity(e).remove::<Riding>();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// gameplay.u's `AnimNotify_ShakeView.NotifyScript`: nothing outside
    /// the radius; inside, every amount times distance / radius, and the
    /// rotation's yaw and pitch passed in that order.
    #[test]
    fn an_animation_shake_scales_with_the_players_distance() {
        let defaults = rc_model::NotifyShake {
            radius: Some(500.0),
            mag: Some([5.0, 5.0, 7.0]),
            rotation_mag: Some([500, 500, 0]),
            in_time: Some(0.3),
            sustain_time: Some(2.0),
            out_time: Some(0.7),
            frequency: Some(1.0),
        };
        let n = rc_model::NotifyShake {
            radius: Some(2000.0),
            rotation_mag: Some([100, 40, 0]),
            ..Default::default()
        };
        assert!(notify_shake_view(&n, &defaults, 2500.0, "t".into()).is_none());
        let s = notify_shake_view(&n, &defaults, 500.0, "t".into()).unwrap();
        assert_eq!(s.offset, [1.25, 1.25, 1.75]);
        assert_eq!((s.yaw_mag, s.pitch_mag), (10.0, 25.0));
        assert_eq!((s.in_time, s.sustain_time, s.out_time), (0.3, 2.0, 0.7));
    }

    /// A walking body rests on the floor under it, whatever height it had.
    #[test]
    fn a_walking_body_rests_on_the_floor() {
        struct Ground(f32);
        impl rc_movement::World for Ground {
            fn sweep(
                &self,
                extent: rc_movement::Vec3,
                start: rc_movement::Vec3,
                end: rc_movement::Vec3,
            ) -> Option<rc_movement::world::Hit> {
                // The box's bottom touches z = self.0 at this point.
                let at = self.0 + extent.z;
                if start.z < at {
                    return Some(rc_movement::world::Hit {
                        time: 0.0,
                        normal: rc_movement::Vec3::new(0.0, 0.0, 1.0),
                        start_solid: true,
                    });
                }
                (end.z <= at).then(|| rc_movement::world::Hit {
                    time: (start.z - at) / (start.z - end.z),
                    normal: rc_movement::Vec3::new(0.0, 0.0, 1.0),
                    start_solid: false,
                })
            }
        }
        let z = floor_under(&Ground(-8000.0), [0.0, 0.0, -7350.0], 900.0, 600.0).unwrap();
        assert!((z - -7400.0).abs() < 0.01, "{z}");
        // Too far below: not found, the height is kept.
        assert!(floor_under(&Ground(-9000.0), [0.0, 0.0, -7350.0], 900.0, 600.0).is_none());
    }

    #[test]
    fn a_yaw_offset_turns_the_passenger() {
        // A bone along the carrier's own axes: Unreal X, Y, Z are Bevy X,
        // Z, Y. A quarter turn of yaw (16384) turns forward to Unreal +Y.
        let frame = [
            [1.0, 2.0, 3.0],
            [0.02, 0.0, 0.0],
            [0.0, 0.0, 0.02],
            [0.0, 0.02, 0.0],
        ];
        let (at, q) = carried_at(
            &Transform::IDENTITY,
            &Transform::IDENTITY,
            frame,
            [50.0, 0.0, 0.0],
            [0, 16384, 0],
        );
        assert!((at - Vec3::new(2.0, 2.0, 3.0)).length() < 1e-5, "{at}");
        let f = q * Vec3::X;
        assert!((f - Vec3::Z).length() < 1e-5, "forward {f}");
        assert!((q * Vec3::Y - Vec3::Y).length() < 1e-5);
    }

    #[test]
    fn rotator_axes_are_unreals() {
        let r = rotator_axes([0, 0, 0]);
        assert_eq!(r, [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]);
        // Pitch up a quarter turn: forward points up.
        let r = rotator_axes([16384, 0, 0]);
        assert!((r[0][2] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn turning_takes_the_short_way_round() {
        let y = turn_toward(3.0, -3.0, 0.1);
        assert!(y > 3.0, "turned the long way: {y}");
        assert!((turn_toward(0.0, 0.05, 0.1) - 0.05).abs() < 1e-4);
    }

    #[test]
    fn root_motion_moves_from_where_the_actor_started() {
        use rc_anim::math::{Quat as AQuat, Transform as AT};
        // The move bone starts 100 up and travels 10 forward (mesh X) and
        // 5 down; the actor faces a quarter turn (Unreal +Y) and is drawn
        // at scale 2.
        let r = RootStart {
            clip: "GEO01fly".into(),
            location: [1000.0, 2000.0, 300.0],
            yaw: std::f32::consts::FRAC_PI_2,
            start: AT {
                rot: AQuat::IDENTITY,
                pos: [0.0, 0.0, 100.0],
            },
        };
        let (at, yaw) = root_moved(&r, &r.start, 2.0);
        assert_eq!(at, r.location, "no jump on the first frame");
        assert!((yaw - r.yaw).abs() < 1e-5);
        let now = AT {
            rot: AQuat::IDENTITY,
            pos: [10.0, 0.0, 95.0],
        };
        let (at, _) = root_moved(&r, &now, 2.0);
        let want = [1000.0, 2020.0, 290.0];
        for k in 0..3 {
            assert!((at[k] - want[k]).abs() < 1e-3, "{at:?}");
        }
    }

    #[test]
    fn a_turn_reads_back_as_unreals_rotator() {
        // The cast places a yaw as Bevy's turn about Y by minus the yaw.
        let r = unreal_rotator(Quat::from_rotation_y(-std::f32::consts::FRAC_PI_2));
        assert!(
            (r[0]).abs() < 0.5 && (r[1] - 16384.0).abs() < 0.5 && r[2].abs() < 0.5,
            "{r:?}"
        );
        // Pitch up a quarter turn's half (8192): forward rises.
        let q = Quat::from_rotation_z(std::f32::consts::FRAC_PI_4);
        let r = unreal_rotator(q);
        assert!(
            (r[0] - 8192.0).abs() < 0.5 && r[1].abs() < 0.5 && r[2].abs() < 0.5,
            "{r:?}"
        );
    }
}
