mod facility;

use std::cell::{Cell, Ref, RefCell};
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;

use crate::constants::{AdminType, Resource};
use crate::constants::{
    FacilityData, FacilityType, FACILITY_DATA, FACILITY_REQUIREMENTS, MAX_FACILITIES,
};
use crate::solver::Action;
use crate::solver::Balance;
use lazy_static::lazy_static;
use nohash_hasher::BuildNoHashHasher;
use rustc_hash::FxHashMap;

use facility::DepositStatus;
pub use facility::Facility;
use rustc_hash::FxHashSet;
use rustc_hash::FxHasher;

/// The facilities `facility_type` (transitively) upgrades from, nearest first.
///
/// Only *facility* requirements are followed (deposit/property requirements such
/// as "ores" or "farmland" are ignored), so this encodes the upgrade hierarchy:
/// `star fortress` yields `[battle station, orbital station]` and `high command`
/// yields `[military base, patrol hq]`. The bottom of a chain (or a facility
/// with no facility prerequisite) yields an empty vec.
pub fn upgrade_predecessors(facility_type: FacilityType) -> &'static [FacilityType] {
    UPGRADE_PREDECESSORS
        .get(&facility_type)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

lazy_static! {
    static ref UPGRADE_PREDECESSORS: HashMap<FacilityType, Vec<FacilityType>, BuildNoHashHasher<u8>> = {
        let mut map = HashMap::with_hasher(BuildNoHashHasher::default());

        for facility_type in FACILITY_DATA.keys() {
            let mut chain = Vec::new();
            let mut current = *facility_type;
            while let Some(reqs) = FACILITY_REQUIREMENTS.get(&current) {
                let Some(prev) = reqs.facilities.first().copied() else {
                    break;
                };
                if chain.contains(&prev) {
                    break; // guard against malformed cyclic data
                }
                chain.push(prev);
                current = prev;
            }
            map.insert(*facility_type, chain);
        }

        map
    };
}

#[derive(Debug, Clone)]
struct PlanetPropertyCache {
    ore: Option<f64>,
    transplutonic_ore: Option<f64>,
    volatiles: Option<f64>,
    organics: Option<f64>,
    farmland: Option<f64>,
    water: bool,
    habitable: bool,
    accessibility_percent: f64,
}

impl PlanetPropertyCache {
    fn new(properties: &FxHashMap<String, f64>) -> Self {
        Self {
            ore: properties.get("ores").copied(),
            transplutonic_ore: properties.get("rare ores").copied(),
            volatiles: properties.get("volatiles").copied(),
            organics: properties.get("organics").copied(),
            farmland: properties.get("farmland").copied(),
            water: properties.get("water").copied().unwrap_or(0.0) > 0.0,
            habitable: properties.get("habitable").is_some(),
            accessibility_percent: properties
                .get("accessibility percent")
                .copied()
                .unwrap_or(0.0),
        }
    }

    fn deposit_status(&self, resource: Resource) -> DepositStatus {
        match resource {
            Resource::Ore => self
                .ore
                .map_or(DepositStatus::Absent, DepositStatus::Present),
            Resource::TransplutonicOre => self
                .transplutonic_ore
                .map_or(DepositStatus::Absent, DepositStatus::Present),
            Resource::Volatiles => self
                .volatiles
                .map_or(DepositStatus::Absent, DepositStatus::Present),
            Resource::Organics => self
                .organics
                .map_or(DepositStatus::Absent, DepositStatus::Present),
            Resource::Food => match (self.farmland, self.water) {
                (None, false) => DepositStatus::Absent,
                (Some(m), false) => DepositStatus::Present(m),
                (None, true) => DepositStatus::Present(0.0),
                (Some(m), true) => DepositStatus::Present(m.max(0.0)),
            },
            _ => DepositStatus::NotDeposit,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuildStatus {
    Unavailable,
    Blocked,
    Ready,
}

#[derive(Debug, Clone)]
pub struct Planet {
    // Names and deposit data are immutable across every simulated timeline.
    name: Arc<str>,
    name_hash: u64,
    properties: Arc<FxHashMap<String, f64>>,
    property_cache: PlanetPropertyCache,
    facilities: Vec<Facility>,
    hazard_rating: f64,
    is_free_port: bool,
    size: u32,
    growth_progress: f64, // % Progress towards next size 0 to 100
    free_port_days: u32,  // Days since becoming a free port
    has_hazard_pay: bool,
    has_decivilized: bool,
    has_colony: bool,
    stability: i32,
    admin: AdminType,
    system_stability_bonus: i32,
    /// Cached economy inputs for the current planet state.
    /// Derived data: income-affecting changes update or invalidate it
    /// (and `get_facility_mut` invalidates pessimistically, since the caller may
    /// mutate the facility). Excluded from `Hash`/`PartialEq`.
    income_cache: RefCell<Option<PlanetEconomy>>,
    /// Growth with no external migration bonus stays fixed between the
    /// same size, building and free-port events as the economy.
    local_growth: Cell<Option<i32>>,
}

/// Per-planet economy inputs for the system-scope market-share income model.
///
/// Commodity export income is not additive across planets (every producer of a
/// commodity shares one `sector + player` denominator), but weighted supply
/// is. Each planet therefore exposes its supply contributions and the system
/// applies `market_value * modded / (sector_supply + raw)` over the summed
/// vectors. `modded` carries this planet's income modifiers (low-stability
/// penalty, highest income multiplier such as Commerce) so allocation happens
/// before colony-level modifiers, matching allocate-then-modify semantics.
#[derive(Debug, Clone, Default)]
pub struct PlanetEconomy {
    /// Non-export income (Population direct revenue), modifiers applied.
    pub direct_income: f64,
    pub upkeep: f64,
    /// Cached alongside income because a schedule tests both safety
    /// targets whenever it observes a new income.
    pub stability: i32,
    pub ground_defense: f64,
    /// `(resource, raw weighted supply, modifier-scaled weighted supply)`,
    /// only entries with positive raw supply.
    pub exports: Vec<(Resource, f64, f64)>,
}

#[derive(Debug, Clone)]
pub(crate) struct PlanetWaitSnapshot {
    size: u32,
    growth_progress: f64,
    free_port_days: u32,
    facility_build_days: Vec<(i32, i32)>,
}

impl Hash for Planet {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name_hash.hash(state);
        self.is_free_port.hash(state);
        self.size.hash(state);
        self.free_port_days.hash(state);
        self.has_hazard_pay.hash(state);
        self.has_decivilized.hash(state);
        self.has_colony.hash(state);
        self.stability.hash(state);
        self.admin.hash(state);
        self.system_stability_bonus.hash(state);

        // Hash f64 values by converting them to bits
        self.hazard_rating.to_bits().hash(state);
        self.growth_progress.to_bits().hash(state);

        // Hash maps by sorting their entries
        let mut prop_entries: Vec<_> = self.properties.iter().collect();
        prop_entries.sort_by(|a, b| a.0.cmp(b.0));
        for (k, v) in prop_entries {
            k.hash(state);
            v.to_bits().hash(state); // Convert f64 to bits before hashing
        }

        // Hash vector of facilities
        for facility in &self.facilities {
            facility.hash(state);
        }
    }
}

impl PartialEq for Planet {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.is_free_port == other.is_free_port
            && self.size == other.size
            && self.free_port_days == other.free_port_days
            && self.has_hazard_pay == other.has_hazard_pay
            && self.has_decivilized == other.has_decivilized
            && self.has_colony == other.has_colony
            && self.stability == other.stability
            && self.admin == other.admin
            && self.system_stability_bonus == other.system_stability_bonus
            && self.hazard_rating == other.hazard_rating
            && self.growth_progress == other.growth_progress
            && self.properties == other.properties
            && self.facilities == other.facilities
    }
}

impl Eq for Planet {}

impl Planet {
    pub fn new(name: String, properties: FxHashMap<String, f64>) -> Self {
        let hazard_rating = properties
            .get("hazard percent")
            .cloned()
            .expect("Planet must have a hazard rating");
        let size = properties.get("size").cloned().unwrap_or(0.0) as u32;
        let property_cache = PlanetPropertyCache::new(&properties);

        let mut facilities = Vec::with_capacity(MAX_FACILITIES);

        // Add default facilities: Population and Spaceport
        if let Some(population) = Facility::new(FacilityType::Population) {
            facilities.push(population);
        }
        if let Some(spaceport) = Facility::new(FacilityType::Spaceport) {
            facilities.push(spaceport);
        }

        let name_hash = Self::_get_planet_name_hash(&name);

        Self {
            name: name.into(),
            name_hash,
            properties: Arc::new(properties),
            property_cache,
            facilities,
            hazard_rating,
            is_free_port: false,
            size,
            growth_progress: 0.0, // Progress towards next size 0 to 100
            free_port_days: 0,
            has_hazard_pay: false,
            has_decivilized: false,
            has_colony: false,
            stability: 5, // Default stability
            admin: AdminType::Base,
            system_stability_bonus: 0,
            income_cache: RefCell::new(None),
            local_growth: Cell::new(None),
        }
    }

    /// Drop the cached economy inputs and growth after a change to the colony.
    #[inline]
    fn invalidate_income_cache(&self) {
        self.local_growth.set(None);
        *self.income_cache.borrow_mut() = None;
    }

    /// The cached economy inputs, computing and storing them on miss.
    pub fn economy(&self) -> Ref<'_, PlanetEconomy> {
        {
            let cache = self.income_cache.borrow();
            if cache.is_some() {
                return Ref::map(cache, |c| c.as_ref().unwrap());
            }
        }
        let economy = self.compute_economy();
        *self.income_cache.borrow_mut() = Some(economy);
        Ref::map(self.income_cache.borrow(), |c| c.as_ref().unwrap())
    }

    fn compute_economy(&self) -> PlanetEconomy {
        let upkeep = self.compute_total_upkeep();
        if !self.has_colony() {
            return PlanetEconomy {
                direct_income: 0.0,
                stability: self.stability(),
                ground_defense: 0.0,
                upkeep,
                exports: Vec::new(),
            };
        }

        let mut production_units = [0.0f64; Resource::COUNT];
        let mut direct_income = 0.0;
        let mut highest_income_mult: f64 = 1.0;
        let accessibility = self.calculate_accessibility();
        for facility in &self.facilities {
            direct_income += facility.collect_export_production(
                self.size,
                self,
                accessibility,
                &mut production_units,
            );
            highest_income_mult = highest_income_mult.max(facility.calculate_income_multiplier());
        }

        let mut modifier = highest_income_mult;
        let stability = self.stability();
        if stability < 5 {
            modifier *= 1.0 - (0.2 * (5 - stability) as f64);
        }

        // Export capacity (wiki.gg Colony): the colony can export one unit of
        // each resource per 10% accessibility, rounded down (cross-faction).
        // Production beyond the cap earns no export income.
        let export_cap = (accessibility / 10.0).floor().max(0.0);
        let exports = Resource::ALL
            .iter()
            .filter(|r| production_units[**r as usize] > 0.0)
            .map(|r| {
                let exported = production_units[*r as usize].min(export_cap);
                let raw = exported * accessibility / 100.0;
                (*r, raw, raw * modifier)
            })
            .filter(|(_, raw, _)| *raw > 0.0)
            .collect();

        PlanetEconomy {
            direct_income: direct_income * modifier,
            stability,
            ground_defense: self.ground_defense_at(stability),
            upkeep,
            exports,
        }
    }

    /// Get the name of this planet
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn name_hash(&self) -> u64 {
        self.name_hash
    }

    pub fn _get_planet_name_hash(name: &str) -> u64 {
        let mut hasher = FxHasher::default();
        name.hash(&mut hasher);
        hasher.finish()
    }

    /// Get the properties of this planet
    pub fn properties(&self) -> &FxHashMap<String, f64> {
        &self.properties
    }

    /// Get the facilities of this planet
    pub fn facilities(&self) -> &Vec<Facility> {
        &self.facilities
    }

    /// Get a facility by its type
    pub fn get_facility(&self, facility_type: FacilityType) -> Option<&Facility> {
        self.facilities
            .iter()
            .find(|f| f.facility_type() == &facility_type)
    }

    /// Get a facility by its type, mutable
    pub fn get_facility_mut(&mut self, facility_type: FacilityType) -> Option<&mut Facility> {
        // Pessimistic: handing out &mut Facility means the caller may change
        // anything income-relevant (improvements, cores, items, build days).
        self.invalidate_income_cache();
        self.facilities
            .iter_mut()
            .find(|f| f.facility_type() == &facility_type)
    }

    /// True if the planet has `facility_type`, or a facility that (transitively)
    /// upgrades from it — e.g. a star fortress satisfies a request for an
    /// orbital or battle station. Used to avoid treating a tier as still
    /// "pending" once a higher tier of the same chain has been built.
    pub fn has_facility_or_upgrade(&self, facility_type: FacilityType) -> bool {
        self.facilities.iter().any(|f| {
            *f.facility_type() == facility_type
                || upgrade_predecessors(*f.facility_type()).contains(&facility_type)
        })
    }

    /// Check if we can add an industry to this planet
    pub fn can_add_industry(&self) -> bool {
        self.facilities.iter().filter(|f| !f.is_structure()).count()
            <= (self.size.saturating_sub(2)) as usize
    }

    /// Checks which facilities are not built yet
    pub fn unbuilt_facilities(&self, only_industries: bool) -> Vec<FacilityType> {
        FACILITY_DATA
            .iter()
            .filter(|&(facility_type, data)| {
                self.get_facility(*facility_type).is_none()
                    && (!data.is_structure || !only_industries)
            })
            .map(|(facility_type, _)| *facility_type)
            .collect()
    }

    /// Add a facility to this planet
    pub fn add_facility(&mut self, facility_type: FacilityType) -> bool {
        // Check if this is an upgrade by looking at requirements
        if let Some(reqs) = FACILITY_REQUIREMENTS.get(&facility_type) {
            for previous in &reqs.facilities {
                if let Some(fac) = self.get_facility_mut(*previous) {
                    return fac.swap_raw(facility_type, false).is_some();
                }
            }
        }

        // If not an upgrade, just add as a new facility
        // Create the new facility
        let new_facility = match Facility::new(facility_type) {
            Some(f) => f,
            None => return false,
        };

        // Only upkeep starts before completion. Appending it in facility
        // order is the same floating-point sum as compute_total_upkeep.
        // Upgrades above replace an operational facility and invalidate via
        // get_facility_mut. Growth can depend on the presence of a port.
        if self.has_colony && new_facility.remaining_build_days() > 0 {
            self.local_growth.set(None);
            if let Some(economy) = self.income_cache.get_mut() {
                economy.upkeep += new_facility.calculate_upkeep(self.hazard_rating, self.size);
            }
        } else {
            self.invalidate_income_cache();
        }
        self.facilities.push(new_facility);
        true
    }

    /// Remove a facility from this planet
    pub fn remove_facility(&mut self, facility_type: FacilityType) -> bool {
        if facility_type == FacilityType::Population || facility_type == FacilityType::Spaceport {
            return false; // Can't remove core facilities
        }
        self.invalidate_income_cache();

        if let Some(reqs) = FACILITY_REQUIREMENTS.get(&facility_type) {
            for down_type in &reqs.facilities {
                let down_type = *down_type;
                if let Some(fac) = self.get_facility_mut(facility_type) {
                    if fac.swap_raw(down_type, true).is_some() {
                        return true;
                    }
                }
            }
        }

        self.facilities
            .retain(|f| f.facility_type() != &facility_type);
        true
    }

    /// Get the hazard rating of this planet
    pub fn hazard_rating(&self) -> f64 {
        self.hazard_rating
    }

    /// Get the total upkeep of this planet
    pub fn total_upkeep(&self) -> f64 {
        self.economy().upkeep
    }

    fn compute_total_upkeep(&self) -> f64 {
        if !self.has_colony() {
            return 0.0;
        }

        let upkeep = self
            .facilities
            .iter()
            .map(|facility| facility.calculate_upkeep(self.hazard_rating, self.size))
            .sum();

        if upkeep < 0.0 {
            panic!("Upkeep is negative for {}: {}", self.name, upkeep);
        } else {
            upkeep
        }
    }

    /// Get the admin type of this planet
    pub fn admin(&self) -> AdminType {
        self.admin
    }

    /// Set the admin type of this planet
    pub fn set_admin(&mut self, admin: AdminType) {
        self.admin = admin;
        self.invalidate_income_cache();
    }

    /// Calculate the accessibility of this planet
    pub fn calculate_accessibility(&self) -> f64 {
        let mut accessibility = self.property_cache.accessibility_percent;

        // Add accessibility bonuses from all facilities
        for facility in &self.facilities {
            accessibility += facility.calculate_accessibility_bonus() * 100.0;
        }

        // Add admin bonus (convert from decimal to percentage)
        accessibility += self.admin.bonuses().accessibility * 100.0;

        // Add size bonus
        accessibility += match self.size {
            0..=4 => 0.0,
            5 => 10.0,
            _ => 10.0 + (self.size - 5) as f64 * 5.0,
        };

        // Free port bonus
        if self.is_free_port {
            // increases to +25% over a year
            // we're doing it in chunks (not perfectly accurate) so we can cache things later
            accessibility += match self.free_port_days / 30 {
                //self.free_port_days as f64 / 365.0 * 0.25;
                0..=6 => 8.33,
                7..=11 => 16.66,
                _ => 25.0,
            }
        }

        accessibility
    }

    /// Set the free port status of this planet
    pub fn set_free_port(&mut self, is_free_port: bool) {
        self.is_free_port = is_free_port;
        self.invalidate_income_cache();
    }

    /// Check if this planet has a free port
    pub fn is_free_port(&self) -> bool {
        self.is_free_port
    }

    /// Get the size of this planet
    pub fn size(&self) -> u32 {
        self.size
    }

    /// Check if this planet has hazard pay
    pub fn has_hazard_pay(&self) -> bool {
        self.has_hazard_pay
    }

    /// Set the hazard pay status of this planet
    pub fn set_hazard_pay(&mut self, enabled: bool) {
        self.has_hazard_pay = enabled;
        self.invalidate_income_cache();
    }

    /// Check if this planet has decivilized
    pub fn has_decivilized(&self) -> bool {
        self.has_decivilized
    }

    /// Set the decivilized status of this planet
    pub fn set_decivilized(&mut self, has_decivilized: bool) {
        self.has_decivilized = has_decivilized;
        self.invalidate_income_cache();
    }

    /// Set the base stability of this planet
    pub fn set_base_stability(&mut self, stability: i32) {
        self.stability = stability;
        self.invalidate_income_cache();
    }

    /// Set the system stability bonus of this planet
    pub fn set_system_stability_bonus(&mut self, bonus: i32) {
        self.system_stability_bonus = bonus;
        self.invalidate_income_cache();
    }

    /// Get the stability of this planet
    pub fn stability(&self) -> i32 {
        let mut total = self.stability; // Base stability

        // Add bonuses from facilities
        for facility in &self.facilities {
            total += facility.calculate_stability_bonus();
        }

        // Add admin bonus
        total += self.admin.bonuses().stability;

        // Add system stability bonus
        total += self.system_stability_bonus;

        // Subtract freeport penalty
        if self.is_free_port {
            // Starts at -1 and goes to -3 over a year
            let penalty = match self.free_port_days / 30 {
                0..=6 => 1,
                7..=11 => 2,
                _ => 3,
            };
            total -= penalty;
        }

        // Subtract deciv subpop penalty
        if self.has_decivilized {
            total -= 2;
        }

        // Stability is clamped to 0..=10 in-game.
        total.clamp(0, 10)
    }

    pub fn ground_defense_strength(&self) -> f64 {
        self.ground_defense_at(self.stability())
    }

    fn ground_defense_at(&self, stability: i32) -> f64 {
        if !self.has_colony() {
            return 0.0;
        }

        // base strength
        let mut strength = if self.size == 3 {
            50.0
        } else {
            100.0 * (self.size - 3) as f64
        };

        // Penalty for low stability
        strength *= 0.25 + stability as f64 * 0.075;

        // Sum up all defense multiplier bonuses and apply them once
        let mut total_defense_bonus = 1.0;
        for facility in &self.facilities {
            total_defense_bonus += facility.calculate_defense_multiplier() - 1.0;
        }

        // Apply the total defense bonus
        strength *= total_defense_bonus;

        strength
    }

    /// Get the growth progress of this planet
    pub fn growth_progress(&self) -> f64 {
        self.growth_progress
    }

    pub(crate) fn snapshot_wait_state(&self) -> PlanetWaitSnapshot {
        PlanetWaitSnapshot {
            size: self.size,
            growth_progress: self.growth_progress,
            free_port_days: self.free_port_days,
            facility_build_days: self
                .facilities
                .iter()
                .map(|f| f.build_days_state())
                .collect(),
        }
    }

    pub(crate) fn restore_wait_state(&mut self, snapshot: &PlanetWaitSnapshot) {
        self.size = snapshot.size;
        self.growth_progress = snapshot.growth_progress;
        self.free_port_days = snapshot.free_port_days;

        if self.facilities.len() != snapshot.facility_build_days.len() {
            panic!(
                "restore_wait_state facility count mismatch for {}: {} != {}",
                self.name,
                self.facilities.len(),
                snapshot.facility_build_days.len()
            );
        }

        for (facility, (cur, total)) in self
            .facilities
            .iter_mut()
            .zip(snapshot.facility_build_days.iter().copied())
        {
            facility.set_build_days_state(cur, total);
        }
        self.invalidate_income_cache();
    }

    /// Set the has colony status of this planet
    pub fn set_has_colony(&mut self, has_colony: bool) {
        self.has_colony = has_colony;
        if has_colony {
            self.size = 3;
            self.growth_progress = 0.0;
        } else {
            self.size = 0;
            self.growth_progress = 0.0;
        }
        self.invalidate_income_cache();
    }

    /// Check if this planet has a colony
    pub fn has_colony(&self) -> bool {
        self.has_colony
    }

    /// Get the number of facilities with improvements
    pub fn get_num_facility_improvements(&self) -> u32 {
        self.facilities
            .iter()
            .filter(|f| f.has_improvements())
            .count() as u32
    }

    /// Update the growth of this planet
    pub fn update_growth(&mut self, days: i32, larger_friendly_colonies: Option<&[(String, u32)]>) {
        const MAX_SIZE: u32 = 6;
        const MIN_SIZE: u32 = 3;

        // Don't grow under minimum
        if self.size <= MIN_SIZE && days < 0 && self.growth_progress <= 0.0 {
            return;
        }
        let old_size = self.size;
        let is_undoing = days < 0;
        let mut remaining_days = days.abs() as u32;
        let mut growth_points = self.calculate_growth_points(larger_friendly_colonies);
        // println!("Days: {} - Growth points: {} - Growth progress: {}", days, growth_points, self.growth_progress);

        // First calculate size changes
        loop {
            let days_to_size_change = if is_undoing {
                self.days_from_last_size_change(Some(growth_points))
            } else {
                self.days_till_next_size(Some(growth_points), larger_friendly_colonies)
            };

            // break if not applicable
            if days_to_size_change.is_none() || days_to_size_change.unwrap() > remaining_days {
                break;
            }

            let days_to_size_change = days_to_size_change.unwrap();

            remaining_days = remaining_days.saturating_sub(days_to_size_change);

            if is_undoing && self.size > MIN_SIZE {
                self.size = self.size.saturating_sub(1);
                growth_points = self.compute_growth_points(larger_friendly_colonies);
                self.growth_progress = 100.0;
            } else if self.size < MAX_SIZE {
                self.size = self.size.saturating_add(1);
                growth_points = self.compute_growth_points(larger_friendly_colonies);
                self.growth_progress = 0.0;
            }
        }

        // Then update growth progress for the remaining days
        // If at max size, will still increase growth, purely for reversability
        let growth_per_day = growth_points as f64 / 30.0;
        let growth = remaining_days as f64 * growth_per_day;
        if is_undoing {
            self.growth_progress -= growth;
        } else {
            self.growth_progress += growth;
        }

        // Update size in the off chance we missed a change
        // TODO: rewrite function to only have to do this once
        if self.growth_progress >= 100.0 && self.size < MAX_SIZE {
            self.size = self.size.saturating_add(1);
            self.growth_progress = self.growth_progress - 100.0;
        } else if self.growth_progress < 0.0 && self.size > MIN_SIZE {
            self.size = self.size.saturating_sub(1);
            self.growth_progress = 100.0 + self.growth_progress;
        }

        // Round growth progress to make reversable
        self.growth_progress = self.growth_progress.round();
        if self.size != old_size {
            self.invalidate_income_cache();
        }
    }

    /// Get the number of days until the next size change
    pub fn days_till_next_size(
        &self,
        growth_points: Option<i32>,
        larger_friendly_colonies: Option<&[(String, u32)]>,
    ) -> Option<u32> {
        if !self.has_colony() || self.size >= 6 || self.size <= 2 {
            return None;
        }

        let growth_points =
            growth_points.unwrap_or_else(|| self.calculate_growth_points(larger_friendly_colonies));
        if growth_points <= 0 {
            return None;
        }

        let remaining_growth = 100.0 - self.growth_progress;
        // println!(" Growth Progress: {}", self.growth_progress);

        let days = (remaining_growth / growth_points as f64 * 30.0).ceil() as u32;

        Some(days)
    }

    /// Get the number of days since the last size change
    pub fn days_from_last_size_change(&self, growth_points: Option<i32>) -> Option<u32> {
        if !self.has_colony() || self.size <= 3 {
            return None;
        }

        let growth_points = growth_points.unwrap_or_else(|| self.calculate_growth_points(None));
        if growth_points <= 0 {
            return None;
        }

        let growth_per_day = growth_points as f64 / 30.0;
        Some((self.growth_progress as f64 / growth_per_day).ceil() as u32)
    }

    /// Calculate the growth points for this planet (% of size per month)
    pub fn calculate_growth_points(
        &self,
        larger_friendly_colonies: Option<&[(String, u32)]>,
    ) -> i32 {
        if larger_friendly_colonies.is_some() {
            return self.compute_growth_points(larger_friendly_colonies);
        }
        if let Some(points) = self.local_growth.get() {
            return points;
        }
        let points = self.compute_growth_points(None);
        self.local_growth.set(Some(points));
        points
    }

    fn compute_growth_points(&self, larger_friendly_colonies: Option<&[(String, u32)]>) -> i32 {
        if !self.has_colony() {
            return 0;
        }
        // TODO: make this based on colony size

        let mut points = 0;

        // Base points from stability
        let stability = self.stability();
        points += stability;

        // Penalty for hazardous conditions
        let hazard_penalty = ((self.hazard_rating - 100.0) / 50.0).ceil() as i32;
        points -= hazard_penalty;

        // Bonus for hazard pay
        if self.has_hazard_pay {
            points += 2;
        }

        // Bonus for habitable property
        if self.property_cache.habitable {
            points += (self.size - 1) as i32;
        }

        // Bonus for deciv subpop
        if self.has_decivilized {
            points += self.size as i32;
        }

        // Penalty for <5 stability
        if stability < 5 {
            points -= (5 - stability) as i32;
        }

        // TODO: add mild climate property so we can give a bonus for it too

        // Bonus for free port status
        if self.is_free_port {
            let months = self.free_port_days / 30;
            points += match months {
                0..=6 => 1,
                7..=11 => 2,
                _ => 3,
            };
        }

        // Bonuses for spaceport and megaport
        if let Some(spaceport) = self.get_facility(FacilityType::Spaceport) {
            points += 2;
            if spaceport.has_improvements() {
                points += 1;
            }
        }
        if let Some(megaport) = self.get_facility(FacilityType::Megaport) {
            points += self.size as i32;
            if megaport.has_improvements() {
                points += 2;
            }
        }

        // Bonus from larger friendly colonies
        if let Some(colonies) = larger_friendly_colonies {
            let largest_bonus = colonies
                .iter()
                .map(|(_, size)| (*size as i32 - self.size as i32).clamp(0, 3))
                .max()
                .unwrap_or(0);
            points += largest_bonus;
        }

        points
    }

    /// Get the population of this planet
    pub fn get_population(&self) -> f64 {
        // Population formula: P = 10^(n+g)
        // where n is colony size and g is growth progress
        10.0f64.powf((self.size as f64) + (self.growth_progress as f64 / 100.0))
    }

    /// Calculate the total production of a specific resource from all facilities
    pub fn calculate_resource_production(&self, resource: Resource) -> f64 {
        if !self.has_colony() {
            return 0.0;
        }

        // Extraction resources are gated on deposit presence and get the deposit's
        // abundance modifier added as a bonus; non-deposit resources are unaffected.
        let production_bonus = match facility::deposit_status(resource, self) {
            facility::DepositStatus::Absent => return 0.0, // no deposit -> no production
            facility::DepositStatus::Present(modifier) => modifier,
            facility::DepositStatus::NotDeposit => 0.0,
        };

        let mut total_production = 0.0;
        for facility in &self.facilities {
            total_production += facility.calculate_resource_production(
                resource,
                self.size,
                production_bonus,
                self.is_free_port,
            );
        }

        total_production
    }

    /// Get a map of all resources produced by this planet and their amounts
    pub fn get_resource_production(&self) -> FxHashMap<Resource, f64> {
        if !self.has_colony() {
            return FxHashMap::default();
        }

        let mut production = FxHashMap::default();
        let mut seen_resources = FxHashSet::default();

        // Collect all unique resources from all facilities
        for facility in &self.facilities {
            for resource in facility.production().keys() {
                seen_resources.insert(*resource);
            }
        }

        // Calculate production for each resource
        for resource in seen_resources {
            let amount = self.calculate_resource_production(resource);
            if amount > 0.0 {
                production.insert(resource, amount);
            }
        }

        production
    }

    /// Free-port maturity bucket; boundaries match the accessibility/stability tiers
    /// in `calculate_accessibility` and `stability` (changes at month 7 and month 12).
    pub(crate) fn free_port_bucket(free_port_days: u32) -> u32 {
        match free_port_days / 30 {
            0..=6 => 0,
            7..=11 => 1,
            _ => 2,
        }
    }

    pub(crate) fn current_free_port_bucket(&self) -> u32 {
        Self::free_port_bucket(self.free_port_days)
    }

    /// Get the gross income of this planet (per month), as if it were the
    /// only player colony: each commodity's market-share denominator is
    /// `sector_supply + this planet's weighted supply`. In a multi-planet
    /// system the authoritative figure is `System::get_gross_income`, which
    /// pools supply across colonies.
    pub fn get_gross_income(&self) -> f64 {
        let economy = self.economy();
        let mut gross_income = economy.direct_income;
        for &(resource, raw, modded) in &economy.exports {
            gross_income +=
                resource.market_value() as f64 * modded / (resource.sector_supply() as f64 + raw);
        }
        gross_income
    }

    /// Get the net income of this planet (per month)
    pub fn get_net_income(&self) -> f64 {
        if !self.has_colony() {
            return 0.0;
        }

        let mut net_income = self.get_gross_income();
        let total_upkeep = self.total_upkeep();
        net_income -= total_upkeep;
        net_income
    }

    /// Advance this colony's local time-dependent state by one month
    /// (free-port maturity, growth, construction). Returns whether anything
    /// that can affect income or upkeep changed this month (free-port bucket,
    /// size, or a facility finishing construction), so callers can skip
    /// income recomputation on quiet months. Invalidates the economy cache.
    pub(crate) fn advance_month(&mut self) -> bool {
        if !self.has_colony() {
            return false;
        }

        let mut changed = false;

        if self.is_free_port {
            let last_bucket = self.current_free_port_bucket();
            self.free_port_days = self.free_port_days.saturating_add(30);
            if self.current_free_port_bucket() != last_bucket {
                self.local_growth.set(None);
                changed = true;
            }
        }

        let last_size = self.size;
        self.update_growth(30, None);
        changed |= self.size != last_size;

        for facility in &mut self.facilities {
            let was_building = facility.remaining_build_days() > 0;
            facility.progress_build_days(30);
            changed |= was_building && facility.remaining_build_days() <= 0;
        }

        // Quiet months mutate only income-neutral state (growth progress,
        // mid-construction build days, intra-bucket free-port days), so the
        // economy cache stays valid unless `changed` fired. Keeping it warm is
        // what lets the system-level Wait accrual recompute only the planets
        // that actually changed.
        if changed {
            self.invalidate_income_cache();
        }
        changed
    }

    /// Will progress buildings and growth, and return incomes. The returned
    /// incomes use this planet's standalone market share (see
    /// `get_gross_income`); credit accrual in multi-planet systems is owned by
    /// `State`, which pools supply across colonies per month.
    pub fn wait(&mut self, months: u32, debug: bool) -> (f64, f64) {
        if !self.has_colony() {
            return (0.0, 0.0);
        }

        let mut gross_income: f64 = 0.0;
        let mut net_income: f64 = 0.0;
        let mut last_gross = 0.0;
        let mut last_net = 0.0;

        for i in 0..months {
            let changed = self.advance_month();

            // Calculate monthly income
            if i == 0 || changed {
                last_gross = self.get_gross_income();
                last_net = last_gross - self.total_upkeep();
            }

            // Accumulate income
            gross_income += last_gross;
            net_income += last_net;

            if debug {
                println!(
                    "WAIT - Gross: {:.2}, Net: {:.2}, Growth: {:.2}, Growth P: {}, Size: {}",
                    last_gross.round(),
                    last_net.round(),
                    self.growth_progress.round(),
                    self.calculate_growth_points(None),
                    self.size
                );
                println!(
                    "Accumulated income: Gross: {:.2}, Net: {:.2}",
                    gross_income.round(),
                    net_income.round()
                );
            }
        }

        // Return total income
        (gross_income, net_income)
    }

    /// Will undo the effects of wait and return negative incomes
    pub fn undo_wait(&mut self, months: u32, debug: bool) -> (f64, f64) {
        if !self.has_colony() {
            return (0.0, 0.0);
        }

        let mut gross_income: f64 = 0.0;
        let mut net_income: f64 = 0.0;

        if debug {
            println!(
                "\nUNDO WAIT - Growth: {}, Size: {}",
                self.growth_progress.round(),
                self.size
            );
            println!(
                "Accumulated income: Gross: {}, Net: {}",
                gross_income.round(),
                net_income.round()
            );
        }

        // For each month, we need to:
        // 1. Calculate income for that month (before undoing changes)
        // 2. Undo growth progress
        // 3. Undo facility build progress
        let mut last_free_port_days = self.free_port_days;
        let mut last_fac_build_days = Vec::with_capacity(self.facilities.len());
        let mut last_size = self.size;
        let mut last_gross: f64 = 0.0;
        let mut last_net: f64 = 0.0;
        for facility in &self.facilities {
            last_fac_build_days.push(facility.remaining_build_days());
        }
        for i in 0..months {
            // First calculate income for this month before undoing changes
            if i == 0
                || (Self::free_port_bucket(last_free_port_days)
                    != Self::free_port_bucket(self.free_port_days))
                || self
                    .facilities
                    .iter()
                    .zip(last_fac_build_days.iter())
                    .any(|(fac, last)| fac.remaining_build_days() > 0 && *last <= 0)
                || last_size != self.size
            {
                last_gross = self.get_gross_income();
                last_net = last_gross - self.total_upkeep();
            }

            gross_income += last_gross;
            net_income += last_net;

            // Undo facility build progress
            for (index, facility) in &mut self.facilities.iter_mut().enumerate() {
                last_fac_build_days[index] = facility.remaining_build_days();
                facility.progress_build_days(-30);
            }

            // Undo growth progress - now uses negative days
            last_size = self.size;
            self.local_growth.set(None);
            self.update_growth(-30, None);

            // Update free port days if applicable
            if self.is_free_port {
                last_free_port_days = self.free_port_days;
                self.free_port_days = self.free_port_days.saturating_sub(30);
            }

            // This month's reversals (build days, growth, free-port days) all
            // potentially change income; drop the cache for the next read.
            self.invalidate_income_cache();

            if debug {
                println!(
                    "UNDO WAIT - Gross: {:.2}, Net: {:.2}, Growth: {:.2}, Growth P: {}, Size: {}",
                    last_gross.round(),
                    last_net.round(),
                    self.growth_progress.round(),
                    self.calculate_growth_points(None),
                    self.size
                );
                println!(
                    "Accumulated income: Gross: {:.2}, Net: {:.2}",
                    gross_income.round(),
                    net_income.round()
                );
            }
        }

        (gross_income, net_income)
    }

    /// Check if this planet meets the requirements for a facility.
    ///
    /// Facility requirements (e.g. megaport needs a spaceport) are ALL required.
    /// Property/deposit requirements (e.g. mining lists ores/rare ores/volatiles/organics)
    /// are satisfied if ANY one of them is present on the planet.
    fn meets_facility_requirements(&self, facility_type: FacilityType) -> bool {
        let Some(requirements) = FACILITY_REQUIREMENTS.get(&facility_type) else {
            return true;
        };

        for req in &requirements.facilities {
            // Facility requirement: must be present (these are AND'd together).
            if self.get_facility(*req).is_none() {
                return false;
            }
        }

        self.facility_deposit_requirements_satisfied(facility_type)
    }

    fn facility_deposit_requirements_satisfied(&self, facility_type: FacilityType) -> bool {
        let Some(requirements) = FACILITY_REQUIREMENTS.get(&facility_type) else {
            return true;
        };

        let mut deposit_satisfied = false;
        for req in &requirements.deposits {
            // Property/deposit requirement: any one being present is enough (OR).
            // A deposit counts as present if its column exists at all (its abundance
            // modifier may be 0 or -1); `water` is a boolean condition, so it must be true.
            let present = if *req == "water" {
                self.property_cache.water
            } else {
                self.properties.contains_key(*req)
            };
            if present {
                deposit_satisfied = true;
            }
        }

        requirements.deposits.is_empty() || deposit_satisfied
    }

    pub(crate) fn statically_buildable_facilities(&self) -> Vec<FacilityType> {
        let mut facilities: Vec<FacilityType> = FACILITY_DATA
            .keys()
            .copied()
            .filter(|ft| {
                self.facility_deposit_requirements_satisfied(*ft)
                    && upgrade_predecessors(*ft)
                        .iter()
                        .all(|pre| self.facility_deposit_requirements_satisfied(*pre))
            })
            .collect();
        facilities.sort_unstable();
        facilities
    }

    /// Check the static and dynamic construction rules once for both
    /// action enumeration and a scheduler with a specific build in mind.
    pub(crate) fn build_status(
        &self,
        kind: FacilityType,
        data: &FacilityData,
        free_slot: bool,
    ) -> BuildStatus {
        if self.has_facility_or_upgrade(kind) || !self.meets_facility_requirements(kind) {
            return BuildStatus::Unavailable;
        }
        let previous = FACILITY_REQUIREMENTS
            .get(&kind)
            .and_then(|req| req.facilities.iter().find_map(|f| self.get_facility(*f)));
        // Only a structure -> industry upgrade consumes another slot.
        if previous.is_some_and(|f| f.remaining_build_days() > 0)
            || (!free_slot && !data.is_structure && previous.map_or(true, Facility::is_structure))
        {
            BuildStatus::Blocked
        } else {
            BuildStatus::Ready
        }
    }

    /// Get all possible actions for this planet
    pub fn get_possible_actions(&self, balance: &Balance, exclude_upgrades: bool) -> Vec<Action> {
        let num_actions_estimate = 4 + self.facilities.len() * 2;
        let mut actions = Vec::with_capacity(num_actions_estimate);

        // If this planet is not colonized, return empty list since colonization is handled by System
        if !self.has_colony() {
            return actions;
        }

        // Free port toggle (only add if not already a free port)
        if !self.is_free_port() {
            actions.push(Action::SetFreePort(self.name_hash, true));
        }

        // Hazard pay toggle (only add if not already paying hazard pay)
        if !self.has_hazard_pay {
            actions.push(Action::SetHazardPay(self.name_hash, true));
        }

        // Admin upgrade (only if not already an alpha core)
        if self.admin == AdminType::Base {
            if balance.alpha_cores() > 0 {
                actions.push(Action::UpgradeAdmin(self.name_hash));
            }
        }

        // Add new facilities
        let can_add_industry = self.can_add_industry();
        let mut wait_for_growth = false;
        for (facility_type, facility) in FACILITY_DATA.iter() {
            match self.build_status(*facility_type, facility, can_add_industry) {
                BuildStatus::Ready if balance.credits() >= facility.build_cost as f64 => {
                    actions.push(Action::AddFacility(self.name_hash, *facility_type));
                }
                BuildStatus::Ready | BuildStatus::Blocked
                    if !facility.is_structure && !can_add_industry && !wait_for_growth =>
                {
                    wait_for_growth = true;
                    if let Some(days) = self.days_till_next_size(None, None) {
                        if days > 0 {
                            actions.push(Action::Wait(days.div_ceil(30)));
                        }
                    }
                }
                _ => {}
            }
        }

        for facility in &self.facilities {
            facility.append_possible_actions(self, balance, exclude_upgrades, &mut actions);
        }
        actions
    }

    pub fn _get_differences(&self, other: &Planet) -> Vec<String> {
        let mut differences = Vec::new();
        if self.name != other.name {
            differences.push(format!(
                " Name changed from {} to {}",
                self.name, other.name
            ));
        }

        for (key, value) in self.properties.iter() {
            if let Some(other_value) = other.properties.get(key) {
                if value != other_value {
                    differences.push(format!(
                        " {} changed from {} to {}",
                        key, value, other_value
                    ));
                }
            } else {
                differences.push(format!(" {} was removed", key));
            }
        }

        for (key, value) in other.properties.iter() {
            if !self.properties.contains_key(key) {
                differences.push(format!(" {} was added with value {}", key, value));
            }
        }

        if self.admin != other.admin {
            differences.push(format!(
                " Admin changed from {:?} to {:?}",
                self.admin, other.admin
            ));
        }

        if self.is_free_port != other.is_free_port {
            differences.push(format!(
                " Free port status changed from {} to {}",
                self.is_free_port, other.is_free_port
            ));
        }

        if self.has_hazard_pay != other.has_hazard_pay {
            differences.push(format!(
                " Hazard pay status changed from {} to {}",
                self.has_hazard_pay, other.has_hazard_pay
            ));
        }

        if self.has_decivilized != other.has_decivilized {
            differences.push(format!(
                " Decivilized status changed from {} to {}",
                self.has_decivilized, other.has_decivilized
            ));
        }

        for (self_facility, other_facility) in self.facilities.iter().zip(other.facilities.iter()) {
            let facility_differences = self_facility._get_differences(other_facility);
            for diff in facility_differences {
                differences.push(format!("  Facility {}: {}", self_facility.name(), diff));
            }
        }

        if self.facilities.len() != other.facilities.len() {
            differences.push(format!(
                "Number of facilities changed from {} to {}",
                self.facilities.len(),
                other.facilities.len()
            ));
        }

        differences
    }
}

impl fmt::Display for Planet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let size = if self.has_colony() { self.size } else { 0 };
        write!(
            f,
            "{} (Hazard: {}%, Size: {})",
            self.name, self.hazard_rating as i32, size
        )
    }
}
