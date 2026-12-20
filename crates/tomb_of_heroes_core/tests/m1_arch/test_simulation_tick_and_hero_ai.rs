//! TDD Integration Tests for Simulation Step Orchestration & Hero AI.
//!
//! Validates `SPEC-REQ-SIM-001` through `SPEC-REQ-SIM-004` (`docs/specs/08_simulation_ia_heros.md`).

use tomb_of_heroes_core::chrono::memory::{ChronoHero, HeroState};
use tomb_of_heroes_core::config::GameConfig;
use tomb_of_heroes_core::id::LogicId;
use tomb_of_heroes_core::necro::corpse::{Corpse, HeroClass};
use tomb_of_heroes_core::rng::DungeonMasterSeed;
use tomb_of_heroes_core::topology::coordinates::{FloorId, GridCoord, WorldCoord};
use tomb_of_heroes_core::topology::grid::FloorGrid;
use tomb_of_heroes_core::world::LogicWorld;

#[test]
fn test_simulation_step_clock_and_mana_regeneration() {
    let mut world = LogicWorld::new(GameConfig::default(), DungeonMasterSeed(42));
    assert_eq!(world.current_tick().as_u64(), 0);
    let initial_mana = world.mana();

    // Step 10 ticks
    for _ in 0..10 {
        world.step();
    }

    assert_eq!(world.current_tick().as_u64(), 10);
    assert_eq!(world.mana(), initial_mana + 1);
}

#[test]
fn test_hero_terror_accumulation_and_fsm_transition() {
    let mut world = LogicWorld::new(GameConfig::default(), DungeonMasterSeed(123));

    // Place an intact corpse at (5, 5)
    let corpse_id = LogicId(100);
    let source_id = LogicId(101);
    let corpse = Corpse::new(corpse_id, source_id, HeroClass::Warrior, world.config());
    let corpse_cfg = world.config().corpse;
    let _ = world
        .corpses_mut()
        .place_corpse(corpse, GridCoord::new(5, 5), &corpse_cfg);

    // Register a novice hero at (5, 6) adjacent to the corpse
    let hero_id = LogicId(1);
    let hero = ChronoHero::new_ordinary(
        hero_id,
        HeroClass::Rogue,
        WorldCoord::new(FloorId(0), GridCoord::new(5, 6)),
    );
    world.register_hero(hero);

    assert_eq!(
        world.hero(hero_id).map(|h| h.state),
        Some(HeroState::Infiltrating)
    );

    // Step simulation 20 ticks (1 second)
    for _ in 0..20 {
        world.step();
    }

    let hero_after = world.hero(hero_id);
    assert!(hero_after.is_some());
    let Some(h) = hero_after else {
        return;
    };

    // Terror accumulated and state transitioned to Alerted or Fleeing
    assert!(h.terror_bps.0 > 0);
    assert!(matches!(h.state, HeroState::Alerted | HeroState::Fleeing));
}

#[test]
fn test_hero_movement_speed_and_locomotion() {
    let rogue = ChronoHero::new_ordinary(
        LogicId(1),
        HeroClass::Rogue,
        WorldCoord::new(FloorId(0), GridCoord::new(1, 1)),
    );
    let warrior = ChronoHero::new_ordinary(
        LogicId(2),
        HeroClass::Warrior,
        WorldCoord::new(FloorId(0), GridCoord::new(1, 1)),
    );
    let mage = ChronoHero::new_ordinary(
        LogicId(3),
        HeroClass::Mage,
        WorldCoord::new(FloorId(0), GridCoord::new(1, 1)),
    );

    // Base cooldown: Rogue (6 ticks) < Warrior (10 ticks) < Mage (12 ticks)
    assert_eq!(rogue.move_cooldown_ticks(), 6);
    assert_eq!(warrior.move_cooldown_ticks(), 10);
    assert_eq!(mage.move_cooldown_ticks(), 12);
}

#[test]
fn test_trap_trigger_and_death_conversion_during_step() {
    let mut world = LogicWorld::new(GameConfig::default(), DungeonMasterSeed(777));

    // Setup floor 0 grid with walkable tiles from (1, 1) to (1, 3)
    let floor_grid = FloorGrid::new_with_bounds(FloorId(0), GridCoord::new(0, 0), 10, 10, true);
    world.dungeon_mut().add_floor(floor_grid);

    // Arm a hazard/trap at (1, 2)
    let trap_coord = WorldCoord::new(FloorId(0), GridCoord::new(1, 2));
    world.record_hazard(trap_coord);

    // Spawn a fragile hero at (1, 1) with low HP (15 HP)
    let hero_id = LogicId(1);
    let mut hero = ChronoHero::new_ordinary(
        hero_id,
        HeroClass::Warrior,
        WorldCoord::new(FloorId(0), GridCoord::new(1, 1)),
    );
    hero.current_hp = 10; // Lethal against 35 base spike damage
    hero.target_destination = Some(WorldCoord::new(FloorId(0), GridCoord::new(1, 5)));
    world.register_hero(hero);

    let initial_mana = world.mana();

    // Step simulation enough ticks for warrior to step onto (1, 2)
    for _ in 0..25 {
        world.step();
    }

    // Hero died from trap -> removed from living heroes and converted to corpse
    assert!(world.hero(hero_id).is_none());
    assert!(!world.corpses().is_empty());
    // Mana harvested (+20) + natural regeneration (+2 across 25 ticks)
    assert_eq!(world.mana(), initial_mana + 20 + 2);
}

#[test]
fn test_alerted_hero_entering_fleeing_gets_speed_boost() {
    let mut hero = ChronoHero::new_ordinary(
        LogicId(1),
        HeroClass::Warrior,
        WorldCoord::new(FloorId(0), GridCoord::new(2, 2)),
    );
    // Alerted state slows movement (cooldown 15 for Warrior vs base 10)
    hero.state = HeroState::Alerted;
    hero.is_alerted = true;
    assert_eq!(hero.move_cooldown_ticks(), 15);

    // Transitioning to fleeing must clear Alerted and speed up movement (< 10)
    hero.enter_fleeing();
    assert_eq!(hero.state, HeroState::Fleeing);
    assert!(hero.is_fleeing);
    assert!(!hero.is_alerted);
    assert_eq!(hero.move_cooldown_ticks(), 7);
}

#[test]
fn test_minion_combat_kills_hero_and_harvests_mana() {
    use tomb_of_heroes_core::necro::UndeadKind;

    let mut world = LogicWorld::new(GameConfig::default(), DungeonMasterSeed(101));
    let floor_grid = FloorGrid::new_with_bounds(FloorId(0), GridCoord::new(0, 0), 10, 10, true);
    world.dungeon_mut().add_floor(floor_grid);

    let minion_pos = WorldCoord::new(FloorId(0), GridCoord::new(4, 4));
    let hero_pos = WorldCoord::new(FloorId(0), GridCoord::new(4, 5));
    let minion_res = world.spawn_minion(UndeadKind::SkeletonGuardian, minion_pos);
    assert!(minion_res.is_ok());

    let hero_id = LogicId(50);
    let mut hero = ChronoHero::new_ordinary(hero_id, HeroClass::Mage, hero_pos);
    hero.current_hp = 10; // Fatal against SkeletonGuardian attack (15 raw dmg, 10% armor -> 14 dmg)
    world.register_hero(hero);

    let initial_mana = world.mana();
    world.step();

    assert!(world.hero(hero_id).is_none());
    assert!(!world.corpses().is_empty());
    assert_eq!(world.mana(), initial_mana + 20);
}

#[test]
fn test_acid_trap_shreds_armor_and_applies_poison_and_rogue_disarms_remove_trap() {
    use tomb_of_heroes_core::combat::TrapType;
    use tomb_of_heroes_core::math::BasisPoints;

    // 1. Acid trap applies armor shred and poison DoT
    let mut world = LogicWorld::new(GameConfig::default(), DungeonMasterSeed(42));
    let floor_grid = FloorGrid::new_with_bounds(FloorId(0), GridCoord::new(0, 0), 10, 10, true);
    world.dungeon_mut().add_floor(floor_grid);

    let acid_coord = WorldCoord::new(FloorId(0), GridCoord::new(2, 1));
    world.arm_trap(acid_coord, TrapType::Acid);

    let warrior_id = LogicId(10);
    let mut warrior = ChronoHero::new_ordinary(
        warrior_id,
        HeroClass::Warrior,
        WorldCoord::new(FloorId(0), GridCoord::new(1, 1)),
    );
    warrior.target_destination = Some(WorldCoord::new(FloorId(0), GridCoord::new(5, 1)));
    let initial_armor = warrior.armor_bps;
    let initial_hp = warrior.current_hp;
    world.register_hero(warrior);

    // Step 25 ticks so warrior steps on acid trap at tick 1 and endures 1 poison tick at tick 20
    for _ in 0..25 {
        world.step();
    }

    let w_after = world.hero(warrior_id);
    assert!(w_after.is_some());
    let Some(w) = w_after else {
        return;
    };
    assert_eq!(
        w.armor_bps,
        BasisPoints(initial_armor.0.saturating_sub(2_000))
    );
    assert!(w.current_hp < initial_hp);
    assert!(w.poison_ticks_remaining < 3);

    // 2. Rogue disarm removes trap from traps & hazards and logs it in guild_intel
    let mut disarmed = false;
    for seed_val in 0..50u64 {
        let mut w2 = LogicWorld::new(GameConfig::default(), DungeonMasterSeed(seed_val));
        let fg = FloorGrid::new_with_bounds(FloorId(0), GridCoord::new(0, 0), 10, 10, true);
        w2.dungeon_mut().add_floor(fg);
        let trap_pos = WorldCoord::new(FloorId(0), GridCoord::new(2, 1));
        w2.arm_trap(trap_pos, TrapType::Spikes);

        let mut rogue = ChronoHero::new_ordinary(
            LogicId(20),
            HeroClass::Rogue,
            WorldCoord::new(FloorId(0), GridCoord::new(1, 1)),
        );
        rogue.target_destination = Some(WorldCoord::new(FloorId(0), GridCoord::new(5, 1)));
        w2.register_hero(rogue);

        w2.step();
        if !w2.traps().contains_key(&trap_pos) && !w2.is_hazard(&trap_pos) {
            assert!(w2.guild_intel().known_traps.contains_key(&trap_pos));
            disarmed = true;
            break;
        }
    }
    assert!(
        disarmed,
        "Expected at least one seed where Rogue disarms trap"
    );
}

#[test]
fn test_corpse_terror_is_isolated_per_floor() {
    let mut world = LogicWorld::new(GameConfig::default(), DungeonMasterSeed(123));

    // Place an intact corpse on Floor 1 at (5, 5)
    let corpse = Corpse::new_on_floor(
        LogicId(100),
        LogicId(101),
        HeroClass::Warrior,
        FloorId(1),
        world.config(),
    );
    let corpse_cfg = world.config().corpse;
    let _ = world
        .corpses_mut()
        .place_corpse(corpse, GridCoord::new(5, 5), &corpse_cfg);

    // Place a novice hero on Floor 0 at (5, 6) (same X/Y, different floor)
    let hero_id = LogicId(1);
    let hero = ChronoHero::new_ordinary(
        hero_id,
        HeroClass::Rogue,
        WorldCoord::new(FloorId(0), GridCoord::new(5, 6)),
    );
    world.register_hero(hero);

    for _ in 0..20 {
        world.step();
    }

    let h = world.hero(hero_id);
    assert!(h.is_some());
    let Some(hero_after) = h else {
        return;
    };
    assert_eq!(hero_after.terror_bps.0, 0);
    assert_eq!(hero_after.state, HeroState::Infiltrating);
}
