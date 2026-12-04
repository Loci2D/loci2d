// Canonical state hashing for determinism verification and replay checkpoints (ADR-0007, ADR-0010).

use crate::world::instance::Instance;
use sha2::{Digest, Sha256};

/// Computes a canonical SHA-256 hash of the instance world state on a given tick.
/// Guarantees bit-exact hashing across CPU architectures by iterating entities
/// in sorted key order (BTreeMap) and hashing raw integer bits of fixed-point coordinates.
pub fn compute_canonical_state_hash(instance: &Instance, tick: u64) -> [u8; 32] {
    let mut hasher = Sha256::new();

    // 1. Hash tick number (big-endian)
    hasher.update(tick.to_be_bytes());

    // 2. Hash MatchState
    match &instance.state {
        crate::world::instance::MatchState::Paused => hasher.update([0]),
        crate::world::instance::MatchState::Running => hasher.update([1]),
        crate::world::instance::MatchState::Ended { winner_data } => {
            hasher.update([2]);
            hasher.update((winner_data.len() as u32).to_be_bytes());
            hasher.update(winner_data.as_bytes());
        }
    }

    // 3. Hash globals
    hasher.update((instance.globals.len() as u32).to_be_bytes());
    for (k, v) in &instance.globals {
        hasher.update((k.len() as u32).to_be_bytes());
        hasher.update(k.as_bytes());
        hasher.update((v.len() as u32).to_be_bytes());
        hasher.update(v.as_bytes());
    }

    // 4. Hash active_timers
    hasher.update((instance.active_timers.len() as u32).to_be_bytes());
    for (timer_id, timer) in &instance.active_timers {
        hasher.update((timer_id.len() as u32).to_be_bytes());
        hasher.update(timer_id.as_bytes());
        hasher.update(timer.remaining_ticks.to_be_bytes());
    }

    // 5. Hash active entity count
    let entity_count = instance.entities.len() as u32;
    hasher.update(entity_count.to_be_bytes());

    // 6. Iterate through entities in strict BTreeMap key order (1, 2, 3...)
    for (entity_id, entity) in &instance.entities {
        hasher.update(entity_id.to_be_bytes());
        hasher.update((entity.name.len() as u32).to_be_bytes());
        hasher.update(entity.name.as_bytes());

        // Fixed-point raw integer bits (100% bit-exact across platforms)
        hasher.update(entity.position.x.to_bits().to_be_bytes());
        hasher.update(entity.position.y.to_bits().to_be_bytes());
        hasher.update(entity.velocity.x.to_bits().to_be_bytes());
        hasher.update(entity.velocity.y.to_bits().to_be_bytes());

        let type_id = entity.entity_type.as_u8();
        hasher.update([type_id]);

        hasher.update(entity.collision_filter.layer.to_be_bytes());
        hasher.update(entity.collision_filter.mask.to_be_bytes());

        // Hash navigation component
        if let Some(nav) = &entity.navigation {
            hasher.update([1]);
            if let Some(t) = nav.target {
                hasher.update([1]);
                hasher.update(t.x.to_bits().to_be_bytes());
                hasher.update(t.y.to_bits().to_be_bytes());
            } else {
                hasher.update([0]);
            }
            hasher.update(nav.arrival_tolerance.to_bits().to_be_bytes());
            hasher.update(nav.move_speed.to_bits().to_be_bytes());
            
            hasher.update((nav.waypoints.len() as u32).to_be_bytes());
            for wp in &nav.waypoints {
                hasher.update(wp.x.to_bits().to_be_bytes());
                hasher.update(wp.y.to_bits().to_be_bytes());
            }
            hasher.update((nav.current_waypoint_index as u32).to_be_bytes());
        } else {
            hasher.update([0]);
        }

        // Hash entity properties
        hasher.update((entity.properties.len() as u32).to_be_bytes());
        for (k, v) in &entity.properties {
            hasher.update((k.len() as u32).to_be_bytes());
            hasher.update(k.as_bytes());
            hasher.update((v.len() as u32).to_be_bytes());
            hasher.update(v.as_bytes());
        }

        // Hash non-default sensor and lifetime state (tag-prefixed for backwards compatibility)
        if entity.is_sensor {
            hasher.update([0x5E]);
        }
        if let Some(ticks) = entity.remaining_lifetime_ticks {
            hasher.update([0x4C]);
            hasher.update(ticks.to_be_bytes());
        }

        // Hash non-default circle collider radius (tag-prefixed for backwards compatibility)
        if let Some(radius) = entity.collider_radius()
            && radius != crate::world::entity::Entity::DEFAULT_COLLIDER_RADIUS
        {
            hasher.update([0x52]);
            hasher.update(radius.to_bits().to_be_bytes());
        }
    }

    // 7. Hash MapBounds when customized (preserves backwards-compatible hashes for default arenas)
    if instance.map_bounds != crate::world::physics::MapBounds::default_arena() {
        hasher.update([0xB0]);
        hasher.update(instance.map_bounds.min.x.to_bits().to_be_bytes());
        hasher.update(instance.map_bounds.min.y.to_bits().to_be_bytes());
        hasher.update(instance.map_bounds.max.x.to_bits().to_be_bytes());
        hasher.update(instance.map_bounds.max.y.to_bits().to_be_bytes());
    }

    // 8. Hash StaticObstacles in strict BTreeMap key order when present
    if !instance.static_obstacles.is_empty() {
        hasher.update([0x50]);
        hasher.update((instance.static_obstacles.len() as u32).to_be_bytes());
        for (obstacle_id, obstacle) in &instance.static_obstacles {
            hasher.update(obstacle_id.to_be_bytes());
            hasher.update((obstacle.blueprint.len() as u32).to_be_bytes());
            hasher.update(obstacle.blueprint.as_bytes());
            hasher.update([u8::from(obstacle.is_solid)]);
            hasher.update((obstacle.collision_type.len() as u32).to_be_bytes());
            hasher.update(obstacle.collision_type.as_bytes());
            hasher.update(obstacle.filter.layer.to_be_bytes());
            hasher.update(obstacle.filter.mask.to_be_bytes());

            match &obstacle.shape {
                crate::world::physics::ColliderShape::AABB(aabb) => {
                    hasher.update([0]);
                    hasher.update(aabb.min.x.to_bits().to_be_bytes());
                    hasher.update(aabb.min.y.to_bits().to_be_bytes());
                    hasher.update(aabb.max.x.to_bits().to_be_bytes());
                    hasher.update(aabb.max.y.to_bits().to_be_bytes());
                }
                crate::world::physics::ColliderShape::Circle(circle) => {
                    hasher.update([1]);
                    hasher.update(circle.center.x.to_bits().to_be_bytes());
                    hasher.update(circle.center.y.to_bits().to_be_bytes());
                    hasher.update(circle.radius.to_bits().to_be_bytes());
                }
            }

            hasher.update((obstacle.properties.len() as u32).to_be_bytes());
            for (k, v) in &obstacle.properties {
                hasher.update((k.len() as u32).to_be_bytes());
                hasher.update(k.as_bytes());
                hasher.update((v.len() as u32).to_be_bytes());
                hasher.update(v.as_bytes());
            }
        }
    }

    let result = hasher.finalize();
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&result);
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::entity::{Entity, EntityType};
    use crate::world::fixed_point::DeterministicVector2;

    #[test]
    fn test_canonical_state_hash_determinism() {
        let mut inst1 = Instance::new(1, 30, 10, 42);
        let mut inst2 = Instance::new(1, 30, 10, 42);

        // Add entities in different insertion order to inst1 vs inst2
        let mut e1 = Entity::new(1, "Alice".to_string(), EntityType::Player);
        e1.position = DeterministicVector2::from_f32(10.5, -4.0);
        e1.velocity = DeterministicVector2::from_f32(1.0, 0.0);

        let mut e2 = Entity::new(2, "Bob".to_string(), EntityType::Player);
        e2.position = DeterministicVector2::from_f32(0.0, 5.25);
        e2.velocity = DeterministicVector2::from_f32(0.0, -1.0);

        // inst1: e1 then e2
        inst1.add_entity(e1.clone());
        inst1.add_entity(e2.clone());

        // inst2: e2 then e1 (different insertion order, but BTreeMap sorts them identically)
        inst2.add_entity(e2);
        inst2.add_entity(e1);

        let hash1 = compute_canonical_state_hash(&inst1, 100);
        let hash2 = compute_canonical_state_hash(&inst2, 100);

        assert_eq!(
            hash1, hash2,
            "BTreeMap must guarantee identical state hash regardless of insertion order"
        );
    }

    #[test]
    fn test_canonical_state_hash_changes_on_state_diff() {
        let mut inst = Instance::new(1, 30, 10, 42);
        let mut e = Entity::new(1, "Alice".to_string(), EntityType::Player);
        e.velocity = DeterministicVector2::from_f32(1.0, 2.0);
        inst.add_entity(e);

        let hash1 = compute_canonical_state_hash(&inst, 1);
        let hash2 = compute_canonical_state_hash(&inst, 2); // Different tick
        assert_ne!(hash1, hash2);

        let _ = inst.tick(2); // Position advances by velocity
        let hash3 = compute_canonical_state_hash(&inst, 2);
        assert_ne!(hash2, hash3);
    }

    #[test]
    fn test_canonical_state_hash_changes_on_custom_collider_radius() {
        use fixed::types::I16F16;

        let mut inst = Instance::new(1, 30, 10, 42);
        let e_no_collider = Entity::new(1, "Alice".to_string(), EntityType::Player);
        inst.add_entity(e_no_collider);
        let hash_none = compute_canonical_state_hash(&inst, 1);

        inst.entities
            .get_mut(&1)
            .unwrap()
            .set_circle_collider(Entity::DEFAULT_COLLIDER_RADIUS);
        let hash_default = compute_canonical_state_hash(&inst, 1);
        assert_eq!(
            hash_none, hash_default,
            "Default 2.0 collider radius must preserve legacy canonical hash"
        );

        inst.entities
            .get_mut(&1)
            .unwrap()
            .set_circle_collider(I16F16::from_num(2.4));
        let hash_24 = compute_canonical_state_hash(&inst, 1);
        assert_ne!(hash_default, hash_24);

        inst.entities
            .get_mut(&1)
            .unwrap()
            .set_circle_collider(I16F16::from_num(3.0));
        let hash_30 = compute_canonical_state_hash(&inst, 1);
        assert_ne!(hash_24, hash_30);

        inst.entities
            .get_mut(&1)
            .unwrap()
            .set_circle_collider(Entity::DEFAULT_COLLIDER_RADIUS);
        let hash_reverted = compute_canonical_state_hash(&inst, 1);
        assert_eq!(hash_default, hash_reverted);
    }
}
