use crate::logging::{self, LogLevel};
use crate::scripting::CommandBuffer;
use crate::world::entity::EntityType;
use crate::world::fixed_point::DeterministicVector2;
use crate::world::instance::{Instance, MatchState};
use crate::world::physics::{
    ColliderShape, CollisionFilter, DeterministicCircle, TriggerEvent, TriggerEventType,
    deterministic_distance, intersect_shapes, resolve_dynamic_collision, resolve_static_collision,
    swept_circle_vs_shape, update_entity_navigation,
};
use fixed::types::I16F16;
use std::collections::{BTreeMap, BTreeSet};

/// Cached pre-step entity snapshot used during swept CCD ticks to avoid per-tick allocations.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PreStepEntity {
    id: u64,
    old_pos: DeterministicVector2,
    new_pos: DeterministicVector2,
    vel: DeterministicVector2,
    entity_type: EntityType,
    collider: Option<ColliderShape>,
    filter: CollisionFilter,
}

/// Reusable scratch buffers owned by [`Instance`] to eliminate transient per-tick heap allocations.
#[derive(Debug, Default)]
pub(crate) struct SimulationBuffers {
    completed_timers: Vec<String>,
    pre_step: Vec<PreStepEntity>,
    boundary_collisions: Vec<(u64, DeterministicVector2)>,
    static_callbacks: Vec<(u64, u64, DeterministicVector2)>,
    entity_ids: Vec<u64>,
}

impl SimulationBuffers {
    /// Clears all scratch vectors while preserving their allocated heap capacity across ticks.
    fn clear_all(&mut self) {
        self.completed_timers.clear();
        self.pre_step.clear();
        self.boundary_collisions.clear();
        self.static_callbacks.clear();
        self.entity_ids.clear();
    }
}

/// Computes the normalized inward map-boundary contact normal from clamped vs. unclamped positions.
fn compute_boundary_normal(
    clamped_pos: DeterministicVector2,
    unclamped_pos: DeterministicVector2,
) -> DeterministicVector2 {
    let diff_x = clamped_pos.x - unclamped_pos.x;
    let diff_y = clamped_pos.y - unclamped_pos.y;
    let nx = if diff_x > I16F16::ZERO {
        I16F16::ONE
    } else if diff_x < I16F16::ZERO {
        -I16F16::ONE
    } else {
        I16F16::ZERO
    };
    let ny = if diff_y > I16F16::ZERO {
        I16F16::ONE
    } else if diff_y < I16F16::ZERO {
        -I16F16::ONE
    } else {
        I16F16::ZERO
    };
    DeterministicVector2::new(nx, ny).normalize_or_zero()
}

/// Advance physics using deterministic fixed-point integration, resolve solid collisions against
/// static obstacles and dynamic entities, evaluate trigger sensor zones, clamp to map boundaries,
/// and sweep for timed-out sessions.
/// Returns a list of (entity_id, player_name) for any sessions that timed out during this tick.
pub fn tick(instance: &mut Instance, tick_count: u64) -> Result<Vec<(u64, String)>, String> {
    tick_inner(instance, tick_count, true)
}

/// Advances simulation physics without running the wall-clock timeout sweep.
pub fn tick_without_timeouts(instance: &mut Instance, tick_count: u64) -> Result<(), String> {
    tick_inner(instance, tick_count, false).map(|_| ())
}

fn tick_inner(
    instance: &mut Instance,
    tick_count: u64,
    sweep_timeouts: bool,
) -> Result<Vec<(u64, String)>, String> {
    instance.set_active_tick(tick_count);
    let mut cmd_buffer = CommandBuffer::new();
    let mut buffers = std::mem::take(&mut instance.simulation_buffers);

    let run_result = if instance.state == MatchState::Running {
        tick_running(instance, tick_count, &mut cmd_buffer, &mut buffers)
    } else {
        Ok(())
    };

    instance.simulation_buffers = buffers;
    run_result?;

    // 5. Check for timed out clients (skipped when GameLoop already swept timeouts pre-tick)
    let timed_out = if sweep_timeouts {
        let expired = instance.check_timeouts();
        for (entity_id, _) in &expired {
            let _ = instance
                .script_engine
                .on_player_leave(instance, *entity_id, &mut cmd_buffer);
            cmd_buffer.push(crate::scripting::command::Command::DestroyEntity {
                entity_id: *entity_id,
            });
        }
        expired
    } else {
        Vec::new()
    };

    let moved_ids = cmd_buffer.flush_and_apply_tracking_moves(instance);
    if !moved_ids.is_empty() && !instance.static_obstacles.is_empty() {
        let unique_ids: BTreeSet<u64> = moved_ids.into_iter().collect();
        for entity_id in unique_ids {
            if let Some(entity) = instance.entities.get_mut(&entity_id) {
                resolve_entity_against_solid_obstacles(
                    &instance.map_bounds,
                    &instance.static_obstacles,
                    entity,
                    true,
                );
            }
        }
    }

    instance.finish_simulated_tick(tick_count);
    Ok(timed_out)
}

/// Projects a solid (non-sensor) entity out of any overlapping solid static obstacles and
/// re-clamps to map bounds. Runs up to 3 passes to cleanly resolve corners between adjacent
/// obstacles in deterministic ascending `obstacle.id` order.
fn resolve_entity_against_solid_obstacles(
    map_bounds: &crate::world::physics::MapBounds,
    static_obstacles: &BTreeMap<u64, crate::world::physics::StaticObstacle>,
    entity: &mut crate::world::entity::Entity,
    project_velocity: bool,
) {
    if entity.is_sensor {
        return;
    }

    for _ in 0..3 {
        let mut any_collided = false;
        for obstacle in static_obstacles.values() {
            if !obstacle.is_solid || !entity.collision_filter.can_collide(&obstacle.filter) {
                continue;
            }
            let Some(entity_shape) = entity.current_collider() else {
                continue;
            };
            let manifold = intersect_shapes(&entity_shape, &obstacle.shape);
            if manifold.is_colliding && manifold.penetration_depth > I16F16::ZERO {
                any_collided = true;
                if project_velocity {
                    resolve_static_collision(
                        &mut entity.position,
                        &mut entity.velocity,
                        &manifold,
                    );
                } else if manifold.normal != DeterministicVector2::ZERO {
                    entity.position.x += manifold.normal.x * manifold.penetration_depth;
                    entity.position.y += manifold.normal.y * manifold.penetration_depth;
                }
                entity.position = match entity.current_collider() {
                    Some(shape) => map_bounds.clamp_shape(&shape),
                    None => map_bounds.clamp_point(entity.position),
                };
            }
        }
        if !any_collided {
            break;
        }
    }
}

fn tick_running(
    instance: &mut Instance,
    tick_count: u64,
    cmd_buffer: &mut CommandBuffer,
    buffers: &mut SimulationBuffers,
) -> Result<(), String> {
    buffers.clear_all();

    for (timer_id, timer) in instance.active_timers.iter_mut() {
        if timer.remaining_ticks > 0 {
            timer.remaining_ticks -= 1;
            if timer.remaining_ticks == 0 {
                buffers.completed_timers.push(timer_id.clone());
            }
        }
    }
    for timer_id in buffers.completed_timers.drain(..) {
        instance.active_timers.remove(&timer_id);
        instance
            .script_engine
            .on_timer_complete(instance, timer_id, cmd_buffer)
            .map_err(|e| e.to_string())?;
    }

    instance
        .script_engine
        .on_tick(instance, tick_count, cmd_buffer)
        .map_err(|e| e.to_string())?;

    // 0. Steering & Destination Navigation Update
    for entity in instance.entities.values_mut() {
        if let Some(ref mut nav) = entity.navigation {
            update_entity_navigation(entity.position, &mut entity.velocity, nav);
        }
    }

    let log_trace_physics = instance.logging_enabled && logging::enabled(LogLevel::Trace);
    let log_debug_physics = instance.logging_enabled && logging::enabled(LogLevel::Debug);

    // 1. Velocity Integration (Candidate Next Position), Swept CCD & Map Bounds Clamping
    let mut swept_static_hits: BTreeMap<(u64, u64), DeterministicVector2> = BTreeMap::new();
    let mut swept_dynamic_hits: BTreeMap<(u64, u64), I16F16> = BTreeMap::new();

    let has_moving_projectiles = instance
        .entities
        .values()
        .any(|e| e.entity_type == EntityType::Projectile && e.velocity != DeterministicVector2::ZERO);

    if !has_moving_projectiles {
        // Fast path: no active moving projectiles, integrate positions directly in place
        for entity in instance.entities.values_mut() {
            let old_pos = entity.position;
            let unclamped_pos = old_pos.saturating_add(entity.velocity);
            let clamped_pos = match entity.collider {
                Some(shape) => instance
                    .map_bounds
                    .clamp_shape(&shape.at_position(unclamped_pos)),
                None => instance.map_bounds.clamp_point(unclamped_pos),
            };

            if clamped_pos != unclamped_pos {
                buffers
                    .boundary_collisions
                    .push((entity.id, compute_boundary_normal(clamped_pos, unclamped_pos)));
            }

            entity.position = clamped_pos;
            if log_trace_physics && entity.position != old_pos {
                crate::log_trace!(
                    tick = tick_count,
                    "Physics",
                    "Player {} moved to ({:.2}, {:.2})",
                    entity.name,
                    entity.position.x.to_num::<f32>(),
                    entity.position.y.to_num::<f32>()
                );
            }
        }
    } else {
        buffers
            .pre_step
            .extend(instance.entities.iter().map(|(&id, e)| PreStepEntity {
                id,
                old_pos: e.position,
                new_pos: e.position,
                vel: e.velocity,
                entity_type: e.entity_type,
                collider: e.collider,
                filter: e.collision_filter,
            }));

        for idx in 0..buffers.pre_step.len() {
            let ent = buffers.pre_step[idx];
            let use_ccd =
                ent.entity_type == EntityType::Projectile && ent.vel != DeterministicVector2::ZERO;

            let unclamped_pos = if use_ccd {
                let radius = match ent.collider {
                    Some(ColliderShape::Circle(c)) => c.radius,
                    Some(ColliderShape::AABB(a)) => a.half_extents().x.min(a.half_extents().y),
                    None => I16F16::ZERO,
                };
                let speed = deterministic_distance(DeterministicVector2::ZERO, ent.vel);
                if speed > I16F16::ZERO {
                    // Sweep against solid static obstacles first so walls stop & occlude the projectile
                    let mut best_static: Option<(I16F16, u64, DeterministicVector2)> = None;
                    for obstacle in instance.static_obstacles.values() {
                        if !obstacle.is_solid || !ent.filter.can_collide(&obstacle.filter) {
                            continue;
                        }
                        if let Some((hit_t, normal)) =
                            swept_circle_vs_shape(ent.old_pos, ent.vel, radius, &obstacle.shape)
                            && best_static.is_none_or(|(best_t, _, _)| hit_t < best_t)
                        {
                            best_static = Some((hit_t, obstacle.id, normal));
                        }
                    }

                    let (travel_dist, candidate_pos) =
                        if let Some((hit_t, obstacle_id, normal)) = best_static {
                            swept_static_hits.insert((obstacle_id, ent.id), normal);
                            let dir = ent.vel / speed;
                            (
                                hit_t,
                                ent.old_pos.saturating_add(DeterministicVector2::new(
                                    dir.x * hit_t,
                                    dir.y * hit_t,
                                )),
                            )
                        } else {
                            (speed, ent.old_pos.saturating_add(ent.vel))
                        };

                    // Sweep the wall-clamped segment against dynamic entities without snagging
                    let sweep_delta = candidate_pos.saturating_sub(ent.old_pos);
                    for other in &buffers.pre_step {
                        if other.id == ent.id || !ent.filter.can_collide(&other.filter) {
                            continue;
                        }
                        let Some(other_shape) = other.collider.map(|s| s.at_position(other.old_pos))
                        else {
                            continue;
                        };
                        if let Some((dyn_t, _normal)) =
                            swept_circle_vs_shape(ent.old_pos, sweep_delta, radius, &other_shape)
                            && dyn_t <= travel_dist
                        {
                            let pair = (ent.id.min(other.id), ent.id.max(other.id));
                            swept_dynamic_hits
                                .entry(pair)
                                .and_modify(|existing| {
                                    if dyn_t < *existing {
                                        *existing = dyn_t;
                                    }
                                })
                                .or_insert(dyn_t);
                        }
                    }

                    candidate_pos
                } else {
                    ent.old_pos.saturating_add(ent.vel)
                }
            } else {
                ent.old_pos.saturating_add(ent.vel)
            };

            let clamped_pos = match ent.collider {
                Some(shape) => instance
                    .map_bounds
                    .clamp_shape(&shape.at_position(unclamped_pos)),
                None => instance.map_bounds.clamp_point(unclamped_pos),
            };

            if clamped_pos != unclamped_pos {
                buffers
                    .boundary_collisions
                    .push((ent.id, compute_boundary_normal(clamped_pos, unclamped_pos)));
            }

            buffers.pre_step[idx].new_pos = clamped_pos;
        }

        for (entity, step) in instance.entities.values_mut().zip(&buffers.pre_step) {
            debug_assert_eq!(entity.id, step.id);
            let old_pos = entity.position;
            entity.position = step.new_pos;
            if log_trace_physics && entity.position != old_pos {
                crate::log_trace!(
                    tick = tick_count,
                    "Physics",
                    "Player {} moved to ({:.2}, {:.2})",
                    entity.name,
                    entity.position.x.to_num::<f32>(),
                    entity.position.y.to_num::<f32>()
                );
            }
        }
    }

    // 2. Static Solid Obstacle Collision Resolution & Static/Boundary Callbacks
    // Evaluated in strict ascending obstacle.id order
    let mut current_solid_collisions = BTreeSet::new();
    for obstacle in instance.static_obstacles.values() {
        if !obstacle.is_solid {
            continue;
        }
        for entity in instance.entities.values_mut() {
            if !entity.collision_filter.can_collide(&obstacle.filter) {
                continue;
            }
            let Some(entity_shape) = entity.current_collider() else {
                continue;
            };
            let manifold = intersect_shapes(&entity_shape, &obstacle.shape);
            if manifold.is_colliding {
                if !entity.is_sensor {
                    resolve_static_collision(
                        &mut entity.position,
                        &mut entity.velocity,
                        &manifold,
                    );
                } else if manifold.penetration_depth > I16F16::ZERO
                    && manifold.normal != DeterministicVector2::ZERO
                {
                    // Position sensor at contact surface without projecting velocity (ADR-0021)
                    // so ricochet scripts can inspect pre-impact velocity cleanly and bounce away.
                    entity.position.x += manifold.normal.x * manifold.penetration_depth;
                    entity.position.y += manifold.normal.y * manifold.penetration_depth;
                }
                buffers
                    .static_callbacks
                    .push((entity.id, obstacle.id, manifold.normal));

                if log_debug_physics {
                    let pair = (entity.id, obstacle.id);
                    current_solid_collisions.insert(pair);
                    if !instance.active_solid_collisions.contains(&pair) {
                        crate::log_debug!(
                            tick = tick_count,
                            "Physics",
                            "Entity {} ('{}') entered static collision with obstacle #{} at ({:.2}, {:.2})",
                            entity.id,
                            entity.name,
                            obstacle.id,
                            entity.position.x.to_num::<f32>(),
                            entity.position.y.to_num::<f32>()
                        );
                    } else if log_trace_physics {
                        crate::log_trace!(
                            tick = tick_count,
                            "Physics",
                            "Entity {} ('{}') collided with obstacle #{} at ({:.2}, {:.2})",
                            entity.id,
                            entity.name,
                            obstacle.id,
                            entity.position.x.to_num::<f32>(),
                            entity.position.y.to_num::<f32>()
                        );
                    }
                }
                // Re-clamp to map bounds to ensure pushback didn't push outside arena
                entity.position = match entity.current_collider() {
                    Some(shape) => instance.map_bounds.clamp_shape(&shape),
                    None => instance.map_bounds.clamp_point(entity.position),
                };
            } else if let Some(&swept_normal) = swept_static_hits.get(&(obstacle.id, entity.id)) {
                buffers
                    .static_callbacks
                    .push((entity.id, obstacle.id, swept_normal));
            }
        }
    }
    if log_debug_physics {
        instance.active_solid_collisions = current_solid_collisions;
    } else if !instance.active_solid_collisions.is_empty() {
        instance.active_solid_collisions.clear();
    }

    for &(entity_id, obstacle_id, normal) in &buffers.static_callbacks {
        instance
            .script_engine
            .on_static_collision(
                instance,
                entity_id,
                obstacle_id,
                normal.x.to_num::<f64>(),
                normal.y.to_num::<f64>(),
                cmd_buffer,
            )
            .map_err(|e| e.to_string())?;
    }

    for &(entity_id, normal) in &buffers.boundary_collisions {
        instance
            .script_engine
            .on_boundary_collision(
                instance,
                entity_id,
                normal.x.to_num::<f64>(),
                normal.y.to_num::<f64>(),
                cmd_buffer,
            )
            .map_err(|e| e.to_string())?;
    }

    // 3. Dynamic Entity-vs-Entity Collision Resolution (50/50 Split Pushback for Rigid, Zero Pushback for Sensors)
    // Evaluated in strict ascending (entity_a.id, entity_b.id) pair order
    let mut current_dynamic_collisions = BTreeSet::new();
    buffers.entity_ids.extend(instance.entities.keys().copied());
    for i in 0..buffers.entity_ids.len() {
        for j in (i + 1)..buffers.entity_ids.len() {
            let id_a = buffers.entity_ids[i];
            let id_b = buffers.entity_ids[j];

            let can_collide = {
                let entity_a = &instance.entities[&id_a];
                let entity_b = &instance.entities[&id_b];
                entity_a
                    .collision_filter
                    .can_collide(&entity_b.collision_filter)
                    && entity_a.collider.is_some()
                    && entity_b.collider.is_some()
            };

            if !can_collide {
                continue;
            }

            let shape_a = instance.entities[&id_a].current_collider().unwrap();
            let shape_b = instance.entities[&id_b].current_collider().unwrap();
            let manifold = intersect_shapes(&shape_a, &shape_b);
            let swept_hit = swept_dynamic_hits.contains_key(&(id_a, id_b));

            if manifold.is_colliding || swept_hit {
                let is_sensor_pair =
                    instance.entities[&id_a].is_sensor || instance.entities[&id_b].is_sensor;

                if !is_sensor_pair && manifold.is_colliding {
                    let mut pos_a = instance.entities[&id_a].position;
                    let mut vel_a = instance.entities[&id_a].velocity;
                    let mut pos_b = instance.entities[&id_b].position;
                    let mut vel_b = instance.entities[&id_b].velocity;

                    resolve_dynamic_collision(
                        &mut pos_a,
                        &mut vel_a,
                        &mut pos_b,
                        &mut vel_b,
                        &manifold,
                    );

                    let entity_a = instance.entities.get_mut(&id_a).unwrap();
                    entity_a.position = pos_a;
                    entity_a.velocity = vel_a;
                    if let Some(shape) = entity_a.current_collider() {
                        entity_a.position = instance.map_bounds.clamp_shape(&shape);
                    }
                    resolve_entity_against_solid_obstacles(
                        &instance.map_bounds,
                        &instance.static_obstacles,
                        entity_a,
                        true,
                    );

                    let entity_b = instance.entities.get_mut(&id_b).unwrap();
                    entity_b.position = pos_b;
                    entity_b.velocity = vel_b;
                    if let Some(shape) = entity_b.current_collider() {
                        entity_b.position = instance.map_bounds.clamp_shape(&shape);
                    }
                    resolve_entity_against_solid_obstacles(
                        &instance.map_bounds,
                        &instance.static_obstacles,
                        entity_b,
                        true,
                    );
                }

                instance
                    .script_engine
                    .on_collision(instance, id_a, id_b, cmd_buffer)
                    .map_err(|e| e.to_string())?;

                if log_debug_physics {
                    let pair = (id_a, id_b);
                    current_dynamic_collisions.insert(pair);
                    let pos_a = instance.entities[&id_a].position;
                    let pos_b = instance.entities[&id_b].position;
                    let name_a = &instance.entities[&id_a].name;
                    let name_b = &instance.entities[&id_b].name;
                    if !instance.active_dynamic_collisions.contains(&pair) {
                        crate::log_debug!(
                            tick = tick_count,
                            "Physics",
                            "Entity {} ('{}') entered dynamic collision with Entity {} ('{}') at ({:.2}, {:.2}) / ({:.2}, {:.2})",
                            id_a,
                            name_a,
                            id_b,
                            name_b,
                            pos_a.x.to_num::<f32>(),
                            pos_a.y.to_num::<f32>(),
                            pos_b.x.to_num::<f32>(),
                            pos_b.y.to_num::<f32>()
                        );
                    } else if log_trace_physics {
                        crate::log_trace!(
                            tick = tick_count,
                            "Physics",
                            "Entity {} ('{}') collided with Entity {} ('{}') at ({:.2}, {:.2}) / ({:.2}, {:.2})",
                            id_a,
                            name_a,
                            id_b,
                            name_b,
                            pos_a.x.to_num::<f32>(),
                            pos_a.y.to_num::<f32>(),
                            pos_b.x.to_num::<f32>(),
                            pos_b.y.to_num::<f32>()
                        );
                    }
                }
            }
        }
    }
    if log_debug_physics {
        instance.active_dynamic_collisions = current_dynamic_collisions;
    } else if !instance.active_dynamic_collisions.is_empty() {
        instance.active_dynamic_collisions.clear();
    }

    // 4. Trigger / Sensor Zone Overlap Evaluation & Lifecycle Events
    instance.trigger_events.clear();
    let mut current_overlaps = BTreeSet::new();

    for (&trigger_id, obstacle) in &instance.static_obstacles {
        if obstacle.is_solid {
            continue;
        }
        for (&entity_id, entity) in &instance.entities {
            if !obstacle.filter.can_collide(&entity.collision_filter) {
                continue;
            }
            let entity_shape = match entity.current_collider() {
                Some(s) => s,
                None => ColliderShape::Circle(DeterministicCircle::new(
                    entity.position,
                    I16F16::ZERO,
                )),
            };
            let manifold = intersect_shapes(&entity_shape, &obstacle.shape);
            if manifold.is_colliding {
                current_overlaps.insert((trigger_id, entity_id));
            }
        }
    }

    // Generate Enter, Stay, Exit events in strictly sorted (trigger_id, entity_id) order
    let all_pairs: BTreeSet<(u64, u64)> = instance
        .previous_trigger_overlaps
        .union(&current_overlaps)
        .copied()
        .collect();

    for (trigger_id, entity_id) in all_pairs {
        let was_present = instance
            .previous_trigger_overlaps
            .contains(&(trigger_id, entity_id));
        let is_present = current_overlaps.contains(&(trigger_id, entity_id));
        let event_type = match (was_present, is_present) {
            (false, true) => {
                instance
                    .script_engine
                    .on_trigger_enter(instance, entity_id, trigger_id, cmd_buffer)
                    .map_err(|e| e.to_string())?;
                TriggerEventType::Enter
            }
            (true, true) => {
                instance
                    .script_engine
                    .on_trigger_stay(instance, entity_id, trigger_id, cmd_buffer)
                    .map_err(|e| e.to_string())?;
                TriggerEventType::Stay
            }
            (true, false) => {
                instance
                    .script_engine
                    .on_trigger_exit(instance, entity_id, trigger_id, cmd_buffer)
                    .map_err(|e| e.to_string())?;
                TriggerEventType::Exit
            }
            (false, false) => unreachable!(),
        };
        instance.trigger_events.push(TriggerEvent::new(
            trigger_id, entity_id, event_type, tick_count,
        ));
    }

    instance.previous_trigger_overlaps = current_overlaps.clone();
    instance.active_trigger_overlaps = current_overlaps;

    // 4.5 Entity Lifetime Countdown (auto-despawn expired projectiles/entities via CommandBuffer)
    for (&entity_id, entity) in instance.entities.iter_mut() {
        if let Some(ref mut remaining) = entity.remaining_lifetime_ticks {
            if *remaining > 0 {
                *remaining -= 1;
                if *remaining == 0 {
                    cmd_buffer.push(crate::scripting::command::Command::DestroyEntity {
                        entity_id,
                    });
                }
            } else {
                cmd_buffer.push(crate::scripting::command::Command::DestroyEntity {
                    entity_id,
                });
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::replay::compute_canonical_state_hash;
    use crate::world::entity::{Entity, EntityType};
    use crate::world::fixed_point::DeterministicVector2;
    use crate::world::instance::Instance;
    use fixed::types::I16F16;

    #[test]
    fn test_simulation_buffers_reused_without_regrowth_and_hash_preserved() {
        let mut instance = Instance::new(1, 30, 60, 42);
        for id in 1..=10u64 {
            let mut player = Entity::new(id, format!("P{}", id), EntityType::Player)
                .with_circle_collider(I16F16::from_num(1));
            player.position = DeterministicVector2::from_i32((id as i32) * 10, 0);
            player.velocity = DeterministicVector2::from_i32(1, 0);
            instance.add_entity(player);
        }

        // Fast path: no moving projectiles -> pre_step stays empty, entity_ids capacity stabilizes
        instance.tick(1).unwrap();
        assert_eq!(instance.simulation_buffers.pre_step.capacity(), 0);
        let ids_cap = instance.simulation_buffers.entity_ids.capacity();
        assert!(ids_cap >= 10);

        instance.tick(2).unwrap();
        assert_eq!(instance.simulation_buffers.entity_ids.capacity(), ids_cap);
        assert_eq!(instance.simulation_buffers.pre_step.capacity(), 0);

        // Add a moving projectile to exercise CCD pre_step buffer reuse
        let mut proj = Entity::new(100, "bolt".to_string(), EntityType::Projectile)
            .with_circle_collider(I16F16::from_num(1));
        proj.position = DeterministicVector2::from_i32(0, 20);
        proj.velocity = DeterministicVector2::from_i32(5, 0);
        instance.add_entity(proj);

        instance.tick(3).unwrap();
        let pre_step_cap = instance.simulation_buffers.pre_step.capacity();
        let ids_cap_ccd = instance.simulation_buffers.entity_ids.capacity();
        assert!(pre_step_cap >= 11);

        for t in 4..=10 {
            instance.tick(t).unwrap();
            assert_eq!(instance.simulation_buffers.pre_step.capacity(), pre_step_cap);
            assert_eq!(instance.simulation_buffers.entity_ids.capacity(), ids_cap_ccd);
        }

        // Canonical state hash must match a fresh instance running the same sequence
        let mut fresh = Instance::new(1, 30, 60, 42);
        for id in 1..=10u64 {
            let mut player = Entity::new(id, format!("P{}", id), EntityType::Player)
                .with_circle_collider(I16F16::from_num(1));
            player.position = DeterministicVector2::from_i32((id as i32) * 10, 0);
            player.velocity = DeterministicVector2::from_i32(1, 0);
            fresh.add_entity(player);
        }
        fresh.tick(1).unwrap();
        fresh.tick(2).unwrap();
        let mut proj2 = Entity::new(100, "bolt".to_string(), EntityType::Projectile)
            .with_circle_collider(I16F16::from_num(1));
        proj2.position = DeterministicVector2::from_i32(0, 20);
        proj2.velocity = DeterministicVector2::from_i32(5, 0);
        fresh.add_entity(proj2);
        for t in 3..=10 {
            fresh.tick(t).unwrap();
        }

        assert_eq!(
            compute_canonical_state_hash(&instance, 10),
            compute_canonical_state_hash(&fresh, 10)
        );
    }
}
