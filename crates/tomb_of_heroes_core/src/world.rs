//! Core simulation world state module.
//!
//! Composes discrete fixed-tick clock, stable ID generator, decoupled PRNG bank,
//! engine gameplay configuration, and cryptographic state hashing.

use std::collections::{BTreeMap, BTreeSet};

use rand_xoshiro::rand_core::RngCore;
use serde::{Deserialize, Serialize};

use crate::campaign::{DungeonHeart, ThreatDirector, WavePhase};
use crate::chrono::command::CoreCommand;
use crate::chrono::memory::{ChronoHero, HeroState};
use crate::combat::{
    calculate_effective_damage, detect_trap, disarm_trap, execute_death_sequence,
    MinionCombatProfile, TrapType,
};
use crate::config::GameConfig;
use crate::hash::{StateHash, StateHasher};
use crate::id::{LogicId, LogicIdError, LogicIdGenerator};
use crate::intel::guild::{GuildIntelRegister, IntelConfidence, TrapIntelRecord};
use crate::intel::veterancy::{TraumaTrait, VeteranProfile};
use crate::math::{apply_bps, div_bps, BasisPoints};
use crate::necro::corpse::{CorpseState, HeroClass};
use crate::necro::error::NecroError;
use crate::necro::necromancy::{raise_undead_with_config, UndeadKind, UndeadMinion};
use crate::necro::terror::{compute_terror_accumulation_with_config, PanicLevel};
use crate::necro::CorpseRegistry;
use crate::rng::{DeterministicRngBank, DungeonMasterSeed, RngStreamKind};
use crate::time::Tick;
use crate::topology::gen::GeneratedDungeon;
use crate::topology::links::VerticalLinkKind;
use crate::topology::shadowcasting::compute_shadowcasting_fov_on_floor;
use crate::topology::{DungeonGrid, FloorId, GridCoord, WorldCoord};

const fn default_spawn_point() -> WorldCoord {
    WorldCoord::new(FloorId(0), GridCoord::new(1, 1))
}

mod world_traps_serde {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S>(
        map: &BTreeMap<WorldCoord, TrapType>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let vec: Vec<(&WorldCoord, &TrapType)> = map.iter().collect();
        vec.serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<BTreeMap<WorldCoord, TrapType>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let vec: Vec<(WorldCoord, TrapType)> = Vec::deserialize(deserializer)?;
        Ok(vec.into_iter().collect())
    }
}

/// Deterministic, headless simulation state of Tomb of Heroes.
///
/// Specified in `docs/specs/01_architecture_determinisme.md` and `docs/specs/08_simulation_ia_heros.md`.
/// Orchestrates discrete ticks, stable entity IDs, decoupled PRNG streams,
/// gameplay configuration, and cryptographic state hashing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicWorld {
    current_tick: Tick,
    id_generator: LogicIdGenerator,
    rng_bank: DeterministicRngBank,
    config: GameConfig,
    corpses: CorpseRegistry,
    heroes: BTreeMap<LogicId, ChronoHero>,
    hazards: BTreeSet<WorldCoord>,
    #[serde(default, with = "world_traps_serde")]
    traps: BTreeMap<WorldCoord, TrapType>,
    dungeon: DungeonGrid,
    minions: BTreeMap<LogicId, UndeadMinion>,
    mana: u32,
    max_mana: u32,
    heart: DungeonHeart,
    campaign: ThreatDirector,
    #[serde(default = "default_spawn_point")]
    spawn_point: WorldCoord,
    #[serde(default)]
    guild_intel: GuildIntelRegister,
}

impl LogicWorld {
    /// Creates a new `LogicWorld` at `Tick(0)` with the given configuration and master seed.
    #[must_use]
    pub fn new(config: GameConfig, seed: DungeonMasterSeed) -> Self {
        Self {
            current_tick: Tick::ZERO,
            id_generator: LogicIdGenerator::new(),
            rng_bank: DeterministicRngBank::new(seed),
            config,
            corpses: CorpseRegistry::new(),
            heroes: BTreeMap::new(),
            hazards: BTreeSet::new(),
            traps: BTreeMap::new(),
            dungeon: DungeonGrid::new(),
            minions: BTreeMap::new(),
            mana: 100,
            max_mana: 200,
            heart: DungeonHeart::default_sanctuary(),
            campaign: ThreatDirector::new(),
            spawn_point: default_spawn_point(),
            guild_intel: GuildIntelRegister::new(),
        }
    }

    /// Returns the current simulation tick.
    #[inline]
    #[must_use]
    pub const fn current_tick(&self) -> Tick {
        self.current_tick
    }

    /// Advances the simulation by exactly one fixed discrete tick.
    ///
    /// Implements `SPEC-REQ-SIM-001` through `SPEC-REQ-SIM-004`.
    pub fn step(&mut self) {
        self.current_tick.advance();
        let current_tick_val = self.current_tick.as_u64();

        // Natural mana regeneration (+1 every 10 ticks)
        if current_tick_val.is_multiple_of(10) {
            self.mana = self.mana.saturating_add(1).min(self.max_mana);
        }

        // Advance corpse decay
        self.corpses.tick_decay_all();

        let hero_ids: Vec<LogicId> = self.heroes.keys().copied().collect();
        let mut heroes_died: BTreeSet<LogicId> = BTreeSet::new();

        // 1. Periodic Poison DoT (every 20 ticks = 1 second)
        if current_tick_val.is_multiple_of(20) {
            for &id in &hero_ids {
                if let Some(hero) = self.heroes.get_mut(&id) {
                    if hero.current_hp == 0
                        || matches!(hero.state, HeroState::Dead | HeroState::Escaped)
                        || hero.poison_ticks_remaining == 0
                    {
                        continue;
                    }
                    hero.current_hp = hero.current_hp.saturating_sub(hero.poison_dmg_per_tick);
                    hero.poison_ticks_remaining = hero.poison_ticks_remaining.saturating_sub(1);
                    if hero.current_hp == 0 {
                        hero.state = HeroState::Dead;
                        heroes_died.insert(id);
                    } else if !hero.is_boss && !hero.is_fleeing && hero.max_hp > 0 {
                        if let Ok(hp_bps) = div_bps(hero.current_hp, hero.max_hp) {
                            if hp_bps < self.config.retreat.hp_threshold {
                                hero.enter_fleeing();
                            }
                        }
                    }
                }
            }
        }

        // 2. Perception, Terror accumulation, and FSM update for all living heroes
        const HERO_VISION_RADIUS: u32 = 8;
        let max_terror_dist = self.config.terror.max_projection_distance;
        for &id in &hero_ids {
            if let Some(hero) = self.heroes.get_mut(&id) {
                if hero.current_hp == 0
                    || matches!(hero.state, HeroState::Dead | HeroState::Escaped)
                {
                    continue;
                }

                // Track explored tiles for guild intelligence transfer on escape
                hero.explored_tiles.insert(hero.position);
                if self.dungeon.floor(hero.position.floor).is_some() {
                    let visible = compute_shadowcasting_fov_on_floor(
                        hero.position.floor,
                        hero.position.coord,
                        HERO_VISION_RADIUS,
                        &self.dungeon,
                        &self.config.topology,
                    );
                    for coord in visible {
                        hero.explored_tiles
                            .insert(WorldCoord::new(hero.position.floor, coord));
                    }
                }

                // Terror from nearby corpses on the same floor only
                let mut terror_delta: u32 = 0;
                for (_cid, coord, corpse) in self.corpses.iter() {
                    if corpse.floor != hero.position.floor || corpse.state == CorpseState::Destroyed
                    {
                        continue;
                    }
                    let dist = hero.position.coord.chebyshev_distance(coord);
                    if dist <= max_terror_dist {
                        let bravery = hero.bravery();
                        terror_delta =
                            terror_delta.saturating_add(compute_terror_accumulation_with_config(
                                dist,
                                corpse.base_terror_potency,
                                bravery,
                                &self.config,
                            ));
                    }
                }
                if terror_delta > 0 {
                    hero.apply_paradox_anxiety(BasisPoints(
                        terror_delta.min(self.config.terror.max_points),
                    ));
                }

                // FSM transitions based on terror
                if hero.terror_bps.0 >= self.config.terror.blind_panic_threshold {
                    if !hero.is_fleeing {
                        hero.enter_fleeing();
                    }
                } else if hero.terror_bps.0 >= self.config.terror.shaken_threshold
                    && hero.state == HeroState::Infiltrating
                {
                    hero.state = HeroState::Alerted;
                    hero.is_alerted = true;
                }
            }
        }

        // 3. Melee combat between undead minions and heroes (SPEC-REQ-COMBAT-003)
        self.resolve_minion_combat_tick(current_tick_val, &hero_ids, &mut heroes_died);

        // 4. Locomotion along A* navmesh & trap triggers
        let mut occupied_tiles: BTreeMap<WorldCoord, LogicId> = BTreeMap::new();
        for (&id, hero) in &self.heroes {
            if hero.current_hp > 0 && !matches!(hero.state, HeroState::Dead | HeroState::Escaped) {
                occupied_tiles.insert(hero.position, id);
            }
        }

        let spawn_point = self.spawn_point;
        let default_target = if self.dungeon.is_passable(self.heart.position) {
            self.heart.position
        } else {
            WorldCoord::new(FloorId(0), GridCoord::new(10, 10))
        };

        for &id in &hero_ids {
            let (can_move, next_coord, is_escaped) = {
                let hero = match self.heroes.get_mut(&id) {
                    Some(h) => h,
                    None => continue,
                };
                if hero.current_hp == 0
                    || matches!(
                        hero.state,
                        HeroState::Dead | HeroState::Escaped | HeroState::Engaged
                    )
                {
                    continue;
                }

                if hero.is_fleeing && hero.position == spawn_point {
                    (false, hero.position, true)
                } else {
                    hero.ticks_since_repath = hero.ticks_since_repath.saturating_add(1);

                    if current_tick_val < hero.next_move_tick {
                        continue;
                    }

                    let target = if hero.is_fleeing {
                        spawn_point
                    } else {
                        hero.target_destination.unwrap_or(default_target)
                    };

                    // Invalidate cached path if next tile became blocked or is an anticipated hazard
                    if let Some(&cached_next) = hero.path.first() {
                        let invalid_step = !self.dungeon.is_passable(cached_next)
                            || hero.avoids_tile(&cached_next);
                        if invalid_step {
                            hero.path.clear();
                        }
                    }

                    if hero.path.is_empty() || hero.ticks_since_repath >= 60 {
                        if let Ok(new_path) =
                            self.dungeon
                                .find_path(hero.position, target, &self.config.topology)
                        {
                            if new_path.len() > 1 {
                                hero.path = new_path[1..].to_vec();
                                hero.ticks_since_repath = 0;
                            }
                        }
                    }

                    if let Some(&next) = hero.path.first() {
                        let is_blocked = match occupied_tiles.get(&next) {
                            Some(&other_id) => other_id < id,
                            None => false,
                        };

                        if is_blocked {
                            hero.wait_ticks = hero.wait_ticks.saturating_add(1);
                            if hero.wait_ticks >= 6 {
                                hero.path.clear();
                                hero.wait_ticks = 0;
                            }
                            continue;
                        }

                        (true, next, false)
                    } else {
                        (false, hero.position, false)
                    }
                }
            };

            if is_escaped {
                self.record_hero_escape(id);
                continue;
            }

            if can_move {
                let (old_pos, fell_into_pitfall) = {
                    let hero = match self.heroes.get_mut(&id) {
                        Some(h) => h,
                        None => continue,
                    };
                    let old_pos = hero.position;
                    hero.position = next_coord;
                    hero.wait_ticks = 0;
                    if !hero.path.is_empty() {
                        hero.path.remove(0);
                    }

                    let mut step_cooldown = hero.move_cooldown_ticks();
                    let mut pitfall_dmg = 0u32;

                    if old_pos.floor != next_coord.floor {
                        for link in self.dungeon.links_at(old_pos) {
                            if link.traverse(old_pos).ok() == Some(next_coord) {
                                step_cooldown = link.kind.traversal_ticks(&self.config.topology);
                                if link.kind == VerticalLinkKind::Pitfall {
                                    pitfall_dmg = link.compute_fall_damage(
                                        BasisPoints::ZERO,
                                        &self.config.topology,
                                    );
                                }
                                break;
                            }
                        }
                    }

                    hero.next_move_tick = current_tick_val.saturating_add(step_cooldown);
                    occupied_tiles.remove(&old_pos);
                    occupied_tiles.insert(next_coord, id);

                    if pitfall_dmg > 0 {
                        hero.current_hp = hero.current_hp.saturating_sub(pitfall_dmg);
                        if hero.current_hp == 0 {
                            hero.state = HeroState::Dead;
                            heroes_died.insert(id);
                        } else if !hero.is_boss && !hero.is_fleeing && hero.max_hp > 0 {
                            if let Ok(hp_bps) = div_bps(hero.current_hp, hero.max_hp) {
                                if hp_bps < self.config.retreat.hp_threshold {
                                    hero.enter_fleeing();
                                }
                            }
                        }
                    }

                    (old_pos, pitfall_dmg > 0)
                };

                let _ = (old_pos, fell_into_pitfall);

                // Check if hero died from pitfall fall before evaluating escape or traps
                let still_alive = self
                    .heroes
                    .get(&id)
                    .is_some_and(|h| h.current_hp > 0 && h.state != HeroState::Dead);
                if !still_alive {
                    continue;
                }

                // Check escape immediately upon stepping onto spawn point while fleeing
                let escaped_now = self
                    .heroes
                    .get(&id)
                    .is_some_and(|h| h.is_fleeing && h.position == spawn_point);
                if escaped_now {
                    self.record_hero_escape(id);
                    continue;
                }

                // 5. Traps & Hazards
                if self.hazards.contains(&next_coord) || self.traps.contains_key(&next_coord) {
                    let trap_type = self
                        .traps
                        .get(&next_coord)
                        .copied()
                        .unwrap_or(TrapType::Spikes);

                    let (hero_class, is_alerted, is_fleeing, panic, has_paranoia, armor_bps) =
                        match self.heroes.get(&id) {
                            Some(h) => (
                                h.hero_class,
                                h.is_alerted,
                                h.is_fleeing,
                                PanicLevel::from_points(h.terror_bps.0, &self.config.terror),
                                h.trauma_traits.contains(&TraumaTrait::TrapParanoia),
                                h.armor_bps,
                            ),
                            None => continue,
                        };

                    let roll = BasisPoints(
                        (self.rng_bank.stream_mut(RngStreamKind::Combat).next_u64() % 10_000)
                            as u32,
                    );
                    let adj_roll = if has_paranoia && !matches!(panic, PanicLevel::BlindPanic) {
                        BasisPoints(roll.0.saturating_sub(4_000))
                    } else {
                        roll
                    };
                    let detected = detect_trap(hero_class, is_alerted, panic, adj_roll);
                    let disarmed = if detected {
                        let disarm_roll = BasisPoints(
                            (self.rng_bank.stream_mut(RngStreamKind::Combat).next_u64() % 10_000)
                                as u32,
                        );
                        disarm_trap(hero_class, disarm_roll)
                    } else {
                        false
                    };

                    if disarmed {
                        self.remove_trap(&next_coord);
                        self.guild_intel.known_traps.insert(
                            next_coord,
                            TrapIntelRecord {
                                trap_type,
                                escape_tick: self.current_tick,
                                initial_confidence: IntelConfidence::FULL,
                            },
                        );
                    } else {
                        let trap_res = trap_type.resolve_damage(is_fleeing, armor_bps);
                        if let Some(hero) = self.heroes.get_mut(&id) {
                            hero.current_hp = hero.current_hp.saturating_sub(trap_res.damage);
                            hero.armor_bps = BasisPoints(
                                hero.armor_bps.0.saturating_sub(trap_res.armor_shred_bps.0),
                            );
                            if trap_res.poison_ticks > 0 {
                                hero.poison_ticks_remaining =
                                    hero.poison_ticks_remaining.max(trap_res.poison_ticks);
                                hero.poison_dmg_per_tick =
                                    hero.poison_dmg_per_tick.max(trap_res.poison_dmg_per_tick);
                            }
                            if hero.current_hp == 0 {
                                hero.state = HeroState::Dead;
                                heroes_died.insert(id);
                            } else if !hero.is_boss && !hero.is_fleeing && hero.max_hp > 0 {
                                if let Ok(hp_bps) = div_bps(hero.current_hp, hero.max_hp) {
                                    if hp_bps < self.config.retreat.hp_threshold {
                                        hero.enter_fleeing();
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // 6. Death sequence execution
        for dead_id in heroes_died {
            let death_pos = match self.heroes.get(&dead_id) {
                Some(h) => {
                    let panicked = h.terror_bps.0 >= self.config.terror.blind_panic_threshold;
                    self.campaign.stats.record_kill(h.hero_class, panicked);
                    self.campaign.record_wave_kill(panicked);
                    h.position
                }
                None => continue,
            };

            let allies: Vec<LogicId> = self
                .heroes
                .iter()
                .filter(|(&k, h)| {
                    k != dead_id
                        && h.current_hp > 0
                        && !matches!(h.state, HeroState::Dead | HeroState::Escaped)
                        && h.position.floor == death_pos.floor
                        && h.position.coord.chebyshev_distance(death_pos.coord) <= 8
                })
                .map(|(&k, _)| k)
                .collect();

            if let Ok(corpse_id) = self.id_generator.allocate() {
                if let Ok(outcome) = execute_death_sequence(
                    dead_id,
                    &mut self.heroes,
                    &mut self.corpses,
                    corpse_id,
                    &self.config,
                    &allies,
                ) {
                    self.mana = self
                        .mana
                        .saturating_add(outcome.mana_harvested)
                        .min(self.max_mana);
                    self.campaign
                        .stats
                        .record_mana_harvested(outcome.mana_harvested);
                }
            }
        }

        // Squad casualty retreat threshold check (SPEC-REQ-INTEL-001)
        if self.campaign.active_incursion_heroes_count > 0 {
            if let Ok(casualty_bps) = div_bps(
                self.campaign.wave_killed,
                self.campaign.active_incursion_heroes_count,
            ) {
                if casualty_bps >= self.config.retreat.casualty_threshold {
                    for hero in self.heroes.values_mut() {
                        if hero.current_hp > 0
                            && !hero.is_boss
                            && !hero.is_fleeing
                            && !matches!(hero.state, HeroState::Dead | HeroState::Escaped)
                        {
                            hero.enter_fleeing();
                        }
                    }
                }
            }
        }

        // 7. Campaign & Incursion progression
        self.resolve_campaign_tick(current_tick_val);
    }

    fn record_hero_escape(&mut self, id: LogicId) {
        if let Some(h) = self.heroes.get_mut(&id) {
            let unhurt = h.current_hp == h.max_hp;
            h.state = HeroState::Escaped;
            for &tile in &h.explored_tiles {
                self.guild_intel.known_tiles.insert(tile);
            }
            let profile = VeteranProfile::new(
                h.hero_id,
                h.hero_id.0,
                h.hero_class,
                h.rank,
                1,
                Vec::new(),
                h.trauma_traits.clone(),
                None,
            );
            self.campaign.escaped_veterans.push(profile);
            self.campaign.stats.record_escape(unhurt);
            self.campaign.record_wave_escape(unhurt);
        }
    }

    fn resolve_minion_combat_tick(
        &mut self,
        current_tick_val: u64,
        hero_ids: &[LogicId],
        heroes_died: &mut BTreeSet<LogicId>,
    ) {
        if self.minions.is_empty() {
            for &id in hero_ids {
                if let Some(hero) = self.heroes.get_mut(&id) {
                    if hero.state == HeroState::Engaged {
                        hero.state = if hero.is_alerted {
                            HeroState::Alerted
                        } else {
                            HeroState::Infiltrating
                        };
                    }
                }
            }
            return;
        }

        // Update hero Engaged state based on adjacent living minions
        for &id in hero_ids {
            let Some(hero) = self.heroes.get_mut(&id) else {
                continue;
            };
            if hero.current_hp == 0
                || matches!(hero.state, HeroState::Dead | HeroState::Escaped)
                || hero.is_fleeing
            {
                continue;
            }
            let has_adjacent_minion = self.minions.values().any(|m| {
                m.hp > 0
                    && m.position.floor == hero.position.floor
                    && m.position.coord.chebyshev_distance(hero.position.coord) <= 1
            });
            if has_adjacent_minion {
                hero.state = HeroState::Engaged;
            } else if hero.state == HeroState::Engaged {
                hero.state = if hero.is_alerted {
                    HeroState::Alerted
                } else {
                    HeroState::Infiltrating
                };
            }
        }

        // Minions attack adjacent living heroes
        let minion_ids: Vec<LogicId> = self.minions.keys().copied().collect();
        for &mid in &minion_ids {
            let (m_pos, m_kind, ready) = match self.minions.get(&mid) {
                Some(m) if m.hp > 0 => (m.position, m.kind, current_tick_val >= m.next_attack_tick),
                _ => continue,
            };
            if !ready {
                continue;
            }

            let target_hero_id = hero_ids.iter().copied().find(|hid| {
                self.heroes.get(hid).is_some_and(|h| {
                    h.current_hp > 0
                        && !matches!(h.state, HeroState::Dead | HeroState::Escaped)
                        && h.position.floor == m_pos.floor
                        && h.position.coord.chebyshev_distance(m_pos.coord) <= 1
                })
            });

            if let Some(hid) = target_hero_id {
                let raw_dmg = m_kind.attack_damage();
                let terror = m_kind.terror_on_hit_bps();
                let ignores_armor = m_kind.ignores_target_armor();
                let blind_panic_threshold = self.config.terror.blind_panic_threshold;
                let hp_threshold = self.config.retreat.hp_threshold;

                if let Some(hero) = self.heroes.get_mut(&hid) {
                    let effective = if ignores_armor {
                        raw_dmg.max(1)
                    } else {
                        calculate_effective_damage(raw_dmg, hero.armor_bps)
                    };
                    hero.current_hp = hero.current_hp.saturating_sub(effective);
                    if terror.0 > 0 {
                        hero.apply_paradox_anxiety(terror);
                    }
                    if hero.current_hp == 0 {
                        hero.state = HeroState::Dead;
                        heroes_died.insert(hid);
                    } else if hero.terror_bps.0 >= blind_panic_threshold {
                        if !hero.is_fleeing {
                            hero.enter_fleeing();
                        }
                    } else if !hero.is_boss && !hero.is_fleeing && hero.max_hp > 0 {
                        if let Ok(hp_bps) = div_bps(hero.current_hp, hero.max_hp) {
                            if hp_bps < hp_threshold {
                                hero.enter_fleeing();
                            }
                        }
                    }
                }

                if let Some(m) = self.minions.get_mut(&mid) {
                    m.next_attack_tick =
                        current_tick_val.saturating_add(m_kind.attack_cooldown_ticks() as u64);
                }
            }
        }

        // Engaged heroes counter-attack adjacent minions
        for &hid in hero_ids {
            let (h_pos, h_class, has_slayer, ready) = match self.heroes.get(&hid) {
                Some(h)
                    if h.current_hp > 0
                        && h.state == HeroState::Engaged
                        && !matches!(h.state, HeroState::Dead | HeroState::Escaped) =>
                {
                    (
                        h.position,
                        h.hero_class,
                        h.trauma_traits.contains(&TraumaTrait::UndeadSlayer),
                        current_tick_val >= h.next_attack_tick,
                    )
                }
                _ => continue,
            };
            if !ready {
                continue;
            }

            let target_minion_id = minion_ids.iter().copied().find(|mid| {
                self.minions.get(mid).is_some_and(|m| {
                    m.hp > 0
                        && m.position.floor == h_pos.floor
                        && m.position.coord.chebyshev_distance(h_pos.coord) <= 1
                })
            });

            if let Some(mid) = target_minion_id {
                let base_dmg: u32 = match h_class {
                    HeroClass::Warrior => 12,
                    HeroClass::Paladin => 14,
                    HeroClass::Rogue => 10,
                    HeroClass::Mage => 14,
                    HeroClass::Cleric => 8,
                };
                if let Some(m) = self.minions.get_mut(&mid) {
                    let boosted = if has_slayer
                        && matches!(
                            m.kind,
                            UndeadKind::SkeletonGuardian | UndeadKind::FleshWallZombie
                        ) {
                        apply_bps(base_dmg, BasisPoints(12_500))
                    } else {
                        base_dmg
                    };
                    let effective = if m.kind == UndeadKind::FleshWallZombie {
                        calculate_effective_damage(boosted, BasisPoints(3_000))
                    } else {
                        boosted
                    };
                    m.hp = m.hp.saturating_sub(effective);
                }
                if let Some(hero) = self.heroes.get_mut(&hid) {
                    hero.next_attack_tick = current_tick_val.saturating_add(20);
                }
            }
        }

        // Remove fallen minions
        self.minions.retain(|_, m| m.hp > 0);
    }

    /// Computes the deterministic 64-bit state hash of the world.
    ///
    /// Specified in `SPEC-REQ-ARCH-005`.
    #[must_use]
    pub fn state_hash(&self) -> StateHash {
        let mut hasher = StateHasher::new();
        match serde_json::to_vec(self) {
            Ok(bytes) => {
                hasher.write_bytes(&bytes);
                hasher.finish()
            }
            Err(_) => StateHash::ZERO,
        }
    }

    /// Returns an immutable reference to the identifier generator.
    #[inline]
    #[must_use]
    pub const fn id_generator(&self) -> &LogicIdGenerator {
        &self.id_generator
    }

    /// Returns a mutable reference to the identifier generator.
    #[inline]
    pub fn id_generator_mut(&mut self) -> &mut LogicIdGenerator {
        &mut self.id_generator
    }

    /// Allocates the next stable `LogicId`.
    #[inline]
    pub fn allocate_id(&mut self) -> Result<LogicId, LogicIdError> {
        self.id_generator.allocate()
    }

    /// Returns an immutable reference to the deterministic PRNG bank.
    #[inline]
    #[must_use]
    pub const fn rng_bank(&self) -> &DeterministicRngBank {
        &self.rng_bank
    }

    /// Returns a mutable reference to the deterministic PRNG bank.
    #[inline]
    pub fn rng_bank_mut(&mut self) -> &mut DeterministicRngBank {
        &mut self.rng_bank
    }

    /// Returns an immutable reference to the engine and gameplay configuration.
    #[inline]
    #[must_use]
    pub const fn config(&self) -> &GameConfig {
        &self.config
    }

    /// Returns an immutable reference to the corpse registry.
    #[inline]
    #[must_use]
    pub const fn corpses(&self) -> &CorpseRegistry {
        &self.corpses
    }

    /// Returns a mutable reference to the corpse registry.
    #[inline]
    pub fn corpses_mut(&mut self) -> &mut CorpseRegistry {
        &mut self.corpses
    }

    /// Registers a hero into the simulation world.
    pub fn register_hero(&mut self, hero: ChronoHero) {
        self.heroes.insert(hero.hero_id, hero);
    }

    /// Returns a reference to a hero by identifier, if present.
    #[must_use]
    pub fn hero(&self, id: LogicId) -> Option<&ChronoHero> {
        self.heroes.get(&id)
    }

    /// Returns a mutable reference to a hero by identifier, if present.
    pub fn hero_mut(&mut self, id: LogicId) -> Option<&mut ChronoHero> {
        self.heroes.get_mut(&id)
    }

    /// Returns an immutable reference to the heroes registry.
    #[inline]
    #[must_use]
    pub const fn heroes(&self) -> &BTreeMap<LogicId, ChronoHero> {
        &self.heroes
    }

    /// Returns a mutable reference to the heroes registry.
    #[inline]
    pub fn heroes_mut(&mut self) -> &mut BTreeMap<LogicId, ChronoHero> {
        &mut self.heroes
    }

    /// Returns the surface entrance spawn point coordinate.
    #[inline]
    #[must_use]
    pub const fn spawn_point(&self) -> WorldCoord {
        self.spawn_point
    }

    /// Sets the surface entrance spawn point coordinate.
    #[inline]
    pub fn set_spawn_point(&mut self, coord: WorldCoord) {
        self.spawn_point = coord;
    }

    /// Applies a generated procedural dungeon layout, synchronizing topology, spawn point, and heart.
    pub fn apply_generated_dungeon(&mut self, gen: GeneratedDungeon) {
        self.dungeon = gen.grid;
        self.spawn_point = gen.spawn_point;
        self.heart.position = gen.dungeon_heart;
    }

    /// Arms a typed trap at the specified world coordinate, synchronizing `traps` and `hazards`.
    pub fn arm_trap(&mut self, coord: WorldCoord, trap_type: TrapType) {
        self.traps.insert(coord, trap_type);
        self.hazards.insert(coord);
    }

    /// Removes a trap/hazard from the specified world coordinate.
    pub fn remove_trap(&mut self, coord: &WorldCoord) {
        self.traps.remove(coord);
        self.hazards.remove(coord);
    }

    /// Returns an immutable reference to all armed typed traps.
    #[inline]
    #[must_use]
    pub const fn traps(&self) -> &BTreeMap<WorldCoord, TrapType> {
        &self.traps
    }

    /// Records an environmental hazard at the specified world coordinate.
    pub fn record_hazard(&mut self, coord: WorldCoord) {
        self.hazards.insert(coord);
    }

    /// Checks whether an environmental hazard exists at the coordinate.
    #[must_use]
    pub fn is_hazard(&self, coord: &WorldCoord) -> bool {
        self.hazards.contains(coord)
    }

    /// Returns an immutable reference to all tracked hazards.
    #[inline]
    #[must_use]
    pub const fn hazards(&self) -> &BTreeSet<WorldCoord> {
        &self.hazards
    }

    /// Returns an immutable reference to the guild intelligence register.
    #[inline]
    #[must_use]
    pub const fn guild_intel(&self) -> &GuildIntelRegister {
        &self.guild_intel
    }

    /// Returns a mutable reference to the guild intelligence register.
    #[inline]
    pub fn guild_intel_mut(&mut self) -> &mut GuildIntelRegister {
        &mut self.guild_intel
    }

    /// Spends mana atomically if sufficient mana is available.
    pub fn try_spend_mana(&mut self, cost: u32) -> bool {
        if self.mana >= cost {
            self.mana = self.mana.saturating_sub(cost);
            true
        } else {
            false
        }
    }

    /// Spawns a guardian undead minion at the specified world coordinate.
    pub fn spawn_minion(
        &mut self,
        kind: UndeadKind,
        pos: WorldCoord,
    ) -> Result<LogicId, LogicIdError> {
        let id = self.id_generator.allocate()?;
        let minion = UndeadMinion::new_guardian(id, kind, pos);
        self.minions.insert(id, minion);
        Ok(id)
    }

    /// Raises an existing corpse into an active undead minion positioned where the corpse lies.
    pub fn raise_corpse_minion(
        &mut self,
        corpse_id: LogicId,
        kind: UndeadKind,
    ) -> Result<LogicId, NecroError> {
        let pos = self
            .corpses
            .corpse_position(corpse_id)
            .ok_or(NecroError::CorpseNotFound)?;
        let minion_id = self
            .id_generator
            .allocate()
            .map_err(|_| NecroError::InvalidCorpseState)?;
        let necro_cfg = self.config.necro;
        let mut avail_mana = self.mana;

        let mut minion = {
            let corpse = self
                .corpses
                .get_corpse_mut(corpse_id)
                .ok_or(NecroError::CorpseNotFound)?;
            let floor = corpse.floor;
            let mut m =
                raise_undead_with_config(corpse, kind, &mut avail_mana, &necro_cfg, minion_id)?;
            m.position = WorldCoord::new(floor, pos);
            m
        };
        self.mana = avail_mana;
        minion.next_attack_tick = self.current_tick.as_u64();
        self.minions.insert(minion_id, minion);
        self.campaign.stats.record_corpse_conversion();
        Ok(minion_id)
    }

    /// Applies a discrete gameplay command mutation to the world.
    pub fn apply_command(&mut self, command: &CoreCommand) {
        match command {
            CoreCommand::ArmTrap {
                floor,
                x,
                y,
                trap_type,
            } => {
                let coord = WorldCoord::new(FloorId(*floor), GridCoord::new(*x, *y));
                self.arm_trap(coord, *trap_type);
            }
            CoreCommand::TriggerTrapManual { .. } => {
                // Trap mechanism trigger
            }
            CoreCommand::TogglePortcullis { .. } => {
                // Portcullis state transition
            }
            CoreCommand::RaiseCorpse {
                corpse_id,
                target_undead,
            } => {
                let _ = self.raise_corpse_minion(*corpse_id, *target_undead);
            }
            CoreCommand::ChannelTemporalRewind { .. } => {
                // High-level command, executed via execute_rewind
            }
        }
    }

    /// Returns an immutable reference to the dungeon topology.
    #[inline]
    #[must_use]
    pub const fn dungeon(&self) -> &DungeonGrid {
        &self.dungeon
    }

    /// Returns a mutable reference to the dungeon topology.
    #[inline]
    pub fn dungeon_mut(&mut self) -> &mut DungeonGrid {
        &mut self.dungeon
    }

    /// Returns an immutable reference to active minions.
    #[inline]
    #[must_use]
    pub const fn minions(&self) -> &BTreeMap<LogicId, UndeadMinion> {
        &self.minions
    }

    /// Returns a mutable reference to active minions.
    #[inline]
    pub fn minions_mut(&mut self) -> &mut BTreeMap<LogicId, UndeadMinion> {
        &mut self.minions
    }

    /// Returns current available dungeon mana.
    #[inline]
    #[must_use]
    pub const fn mana(&self) -> u32 {
        self.mana
    }

    /// Returns maximum available dungeon mana.
    #[inline]
    #[must_use]
    pub const fn max_mana(&self) -> u32 {
        self.max_mana
    }

    /// Sets available dungeon mana.
    #[inline]
    pub fn set_mana(&mut self, mana: u32) {
        self.mana = mana.min(self.max_mana);
    }

    /// Returns an immutable reference to the Dungeon Heart entity.
    #[inline]
    #[must_use]
    pub const fn heart(&self) -> &DungeonHeart {
        &self.heart
    }

    /// Returns a mutable reference to the Dungeon Heart entity.
    #[inline]
    pub fn heart_mut(&mut self) -> &mut DungeonHeart {
        &mut self.heart
    }

    /// Returns an immutable reference to the Campaign Threat Director.
    #[inline]
    #[must_use]
    pub const fn campaign(&self) -> &ThreatDirector {
        &self.campaign
    }

    /// Returns a mutable reference to the Campaign Threat Director.
    #[inline]
    pub fn campaign_mut(&mut self) -> &mut ThreatDirector {
        &mut self.campaign
    }

    /// Initiates an expedition incursion for the current campaign wave.
    pub fn start_incursion(&mut self) {
        if self.campaign.phase != WavePhase::Preparation {
            return;
        }
        // Purge concluded heroes from previous waves
        self.heroes
            .retain(|_, h| !matches!(h.state, HeroState::Dead | HeroState::Escaped));

        let spawn_coord = self.spawn_point;
        let target_dest = self.heart.position;
        let squad =
            self.campaign
                .generate_wave_squad(&mut self.id_generator, spawn_coord, target_dest);
        for hero in squad {
            self.heroes.insert(hero.hero_id, hero);
        }
        self.campaign.phase = WavePhase::Incursion;
        self.campaign.preparation_ticks_remaining = None;
    }

    /// Processes campaign wave progression, heart assaults, and victory/defeat evaluations.
    fn resolve_campaign_tick(&mut self, current_tick: u64) {
        match self.campaign.phase {
            WavePhase::Preparation => {
                if let Some(ref mut remaining) = self.campaign.preparation_ticks_remaining {
                    if *remaining > 0 {
                        *remaining = remaining.saturating_sub(1);
                    }
                    if *remaining == 0 {
                        self.start_incursion();
                    }
                }
            }
            WavePhase::Incursion => {
                // Check heroes assaulting the Dungeon Heart (SPEC-REQ-WAVE-003)
                let heart_pos = self.heart.position;
                let mut heart_damage: u32 = 0;
                for hero in self.heroes.values() {
                    if hero.position == heart_pos
                        && hero.current_hp > 0
                        && matches!(
                            hero.state,
                            HeroState::Infiltrating | HeroState::Alerted | HeroState::Engaged
                        )
                    {
                        // 10 damage / second = 1 damage every 2 ticks at 20 Hz
                        if current_tick.is_multiple_of(2) {
                            heart_damage = heart_damage.saturating_add(1);
                        }
                    }
                }
                if heart_damage > 0 {
                    self.heart.take_damage(heart_damage);
                }

                // Defeat condition check (SPEC-REQ-WAVE-003)
                if self.heart.is_destroyed() {
                    self.campaign.phase = WavePhase::Defeat;
                    return;
                }

                // Check resolution of incursion (SPEC-REQ-WAVE-001 & SPEC-REQ-WAVE-004)
                if self.campaign.active_incursion_heroes_count > 0 {
                    let living_count = self
                        .heroes
                        .values()
                        .filter(|h| {
                            h.current_hp > 0
                                && matches!(
                                    h.state,
                                    HeroState::Infiltrating
                                        | HeroState::Alerted
                                        | HeroState::Engaged
                                        | HeroState::Fleeing
                                )
                        })
                        .count();

                    if living_count == 0 {
                        // Also count any heroes flagged Dead directly without going through death sequence
                        let pending_dead: Vec<(HeroClass, bool)> = self
                            .heroes
                            .values()
                            .filter(|h| matches!(h.state, HeroState::Dead))
                            .map(|h| {
                                let panicked =
                                    h.terror_bps.0 >= self.config.terror.blind_panic_threshold;
                                (h.hero_class, panicked)
                            })
                            .collect();
                        for (hero_class, panicked) in pending_dead {
                            self.campaign.stats.record_kill(hero_class, panicked);
                            self.campaign.record_wave_kill(panicked);
                        }
                        self.heroes
                            .retain(|_, h| !matches!(h.state, HeroState::Dead));

                        let killed = self.campaign.wave_killed;
                        let panic_deaths = self.campaign.wave_panic_deaths;
                        let escaped_unhurt = self.campaign.wave_escaped_unhurt;

                        self.campaign.phase = WavePhase::Debriefing;
                        self.campaign
                            .apply_wave_infamy(killed, panic_deaths, escaped_unhurt);

                        if self.campaign.check_victory_condition() {
                            self.campaign.stats.waves_cleared =
                                self.campaign.stats.waves_cleared.saturating_add(1);
                            self.campaign.phase = WavePhase::Victory;
                        }
                    }
                }
            }
            WavePhase::Debriefing | WavePhase::Victory | WavePhase::Defeat => {}
        }
    }
}
