//! Bevy plugin architecture module.

use bevy::app::{App, Plugin, Update};
use tomb_of_heroes_core::config::TopologyConfig;
use tomb_of_heroes_core::necro::{Corpse, CorpseState, HeroClass};
use tomb_of_heroes_core::rng::DungeonMasterSeed;
use tomb_of_heroes_core::topology::gen::{generate_procedural_dungeon, DungeonGeneratorConfig};
use tomb_of_heroes_core::topology::{FloorId, GridCoord};

use crate::camera::PixelCameraPlugin;
use crate::render::{EntityRenderPlugin, TilemapRenderPlugin};
use crate::simulation::{
    advance_simulation_system, ChronoTimelineResource, FixedTickAccumulator, WorldSimulation,
};
use crate::ui::HudPlugin;
use crate::viewport::ViewportGeometry;

/// Plugin managing fixed-tick simulation integration.
#[derive(Debug, Default, Clone, Copy)]
pub struct SimulationPlugin;

impl Plugin for SimulationPlugin {
    fn build(&self, app: &mut App) {
        if !app.world().contains_resource::<FixedTickAccumulator>() {
            app.init_resource::<FixedTickAccumulator>();
        }
        if !app.world().contains_resource::<WorldSimulation>() {
            let mut sim = WorldSimulation::default();
            initialize_new_campaign(&mut sim, DungeonMasterSeed(42));
            app.insert_resource(sim);
        }
        if !app.world().contains_resource::<ChronoTimelineResource>() {
            let chrono = ChronoTimelineResource::new_for_world(
                app.world().resource::<WorldSimulation>().world(),
            );
            app.insert_resource(chrono);
        }
        app.add_systems(Update, advance_simulation_system);
    }
}

/// Initializes a new campaign dungeon layout and starting corpse props for `Preparation` phase.
///
/// Conforms to `SPEC-REQ-WAVE-001`: no hostile living heroes spawn during preparation.
pub fn initialize_new_campaign(sim: &mut WorldSimulation, seed: DungeonMasterSeed) {
    let gen_config = DungeonGeneratorConfig::default();
    let topo_config = TopologyConfig::default();

    let spawn_coord = match generate_procedural_dungeon(seed, &gen_config, &topo_config) {
        Ok(gen) => {
            let spawn = gen.spawn_point.coord;
            sim.world_mut().apply_generated_dungeon(gen);
            spawn
        }
        Err(_) => GridCoord::new(6, 6),
    };

    // Locate passable tiles near spawn_point on Floor 0 for starting corpses
    let floor_id = sim.spawn_point().floor;
    let offsets = [
        (1, 0),
        (0, 1),
        (-1, 0),
        (0, -1),
        (1, 1),
        (-1, 1),
        (1, -1),
        (-1, -1),
    ];
    let mut passable_spots = Vec::new();
    for (dx, dy) in offsets {
        let candidate = GridCoord::new(spawn_coord.x + dx, spawn_coord.y + dy);
        if sim
            .dungeon()
            .floor(floor_id)
            .is_some_and(|f| f.is_passable(candidate))
        {
            passable_spots.push(candidate);
        }
    }
    if passable_spots.is_empty() {
        passable_spots.push(spawn_coord);
    }

    let corpse_cfg = sim.config().corpse;
    let spot1 = passable_spots[0];
    let spot2 = passable_spots.get(1).copied().unwrap_or(spot1);

    // Corpse 1: Intact Rogue corpse (can be raised into a minion immediately)
    if let Ok(id) = sim.allocate_id() {
        if let Ok(src) = sim.allocate_id() {
            let mut corpse =
                Corpse::new_on_floor(id, src, HeroClass::Rogue, floor_id, sim.config());
            corpse.state = CorpseState::Intact;
            let _ = sim.corpses_mut().place_corpse(corpse, spot1, &corpse_cfg);
        }
    }
    // Corpse 2: Damaged Cleric corpse
    if let Ok(id) = sim.allocate_id() {
        if let Ok(src) = sim.allocate_id() {
            let mut corpse =
                Corpse::new_on_floor(id, src, HeroClass::Cleric, floor_id, sim.config());
            corpse.state = CorpseState::Damaged;
            corpse.structural_hp = 20;
            let _ = sim.corpses_mut().place_corpse(corpse, spot2, &corpse_cfg);
        }
    }

    let _ = FloorId(0);
}

/// Plugin managing viewport scaling and letterboxing.
#[derive(Debug, Default, Clone, Copy)]
pub struct ViewportPlugin;

impl Plugin for ViewportPlugin {
    fn build(&self, app: &mut App) {
        if !app.world().contains_resource::<ViewportGeometry>() {
            app.init_resource::<ViewportGeometry>();
        }
    }
}

/// Root application plugin combining camera, rendering, HUD, and simulation systems.
#[derive(Debug, Default, Clone, Copy)]
pub struct TombOfHeroesAppPlugin;

impl Plugin for TombOfHeroesAppPlugin {
    fn build(&self, app: &mut App) {
        app.add_plugins((
            SimulationPlugin,
            ViewportPlugin,
            PixelCameraPlugin,
            TilemapRenderPlugin,
            EntityRenderPlugin,
            HudPlugin,
        ));
    }
}
