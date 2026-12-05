// How entity updates are processed (to avoid issues with shared worlds)
// - every client in a shared world receives the same update packets for an
//   entity it has loaded, so an update must be applied by one client only.
// - that client is the entity's [`UpdatesOwner`]: the first client to get an
//   update for it becomes the owner, and only the owner applies updates.
// - when the owner no longer has the entity loaded (it was unloaded for it, the
//   client changed worlds or disconnected: it left the entity's `LoadedBy`),
//   the next client that gets an update for it becomes the new owner. This way
//   an entity keeps moving as long as any client sees it.
// - a client never updates another client's own entity (`LocalEntity`).

use std::sync::Arc;

use azalea_core::entity_id::MinecraftEntityId;
use azalea_entity::{LoadedBy, LocalEntity};
use azalea_world::PartialWorld;
use bevy_ecs::prelude::*;
use derive_more::{Deref, DerefMut};
use parking_lot::RwLock;
use tracing::{debug, warn};

use crate::packet::as_system;

/// An [`EntityCommand`] that applies a "relative update" to an entity, which
/// means this update won't be run multiple times by different clients in the
/// same world.
///
/// This is used to avoid a bug where when there's multiple clients in the same
/// world and an entity sends a relative move packet to all clients, its
/// position gets desynced since the relative move is applied multiple times.
///
/// Don't use this unless you actually got an entity update packet that all
/// other clients within render distance will get too. You usually don't need
/// this when the change isn't relative either.
pub struct RelativeEntityUpdate {
    pub partial_world: Arc<RwLock<PartialWorld>>,
    // a function that takes the entity and updates it
    pub update: Box<dyn FnOnce(&mut EntityWorldMut) + Send + Sync>,
}
impl RelativeEntityUpdate {
    pub fn new(
        partial_world: Arc<RwLock<PartialWorld>>,
        update: impl FnOnce(&mut EntityWorldMut) + Send + Sync + 'static,
    ) -> Self {
        Self {
            partial_world,
            update: Box::new(update),
        }
    }
}

/// The client that applies the updates of this entity in a shared world.
///
/// This is used for making sure two clients don't do the same relative update
/// on an entity, while any client that has the entity loaded can take over
/// when the owner stops seeing it.
///
/// If an entity is local (i.e. it's a client/LocalEntity), this component
/// should NOT be present in the entity.
#[derive(Component, Clone, Copy, Debug, Deref, DerefMut, PartialEq, Eq)]
pub struct UpdatesOwner(pub Entity);

pub type EntityUpdateQuery<'world, 'state, 'a> = Query<
    'world,
    'state,
    (
        &'a MinecraftEntityId,
        Option<&'a UpdatesOwner>,
        Option<&'a LocalEntity>,
        Option<&'a LoadedBy>,
    ),
>;

/// Whether `client` applies the updates of an entity owned by `owner` and
/// loaded by `loaded_by` (see [`UpdatesOwner`]). `Some(true)` means it does and
/// becomes the owner.
pub(crate) fn owns_updates(
    client: Entity,
    owner: Option<UpdatesOwner>,
    loaded_by: Option<&LoadedBy>,
) -> Option<bool> {
    match owner {
        Some(UpdatesOwner(owner)) if owner == client => Some(false),
        // an entity without LoadedBy is never unloaded, so its owner keeps it
        Some(UpdatesOwner(owner)) if loaded_by.is_none_or(|l| l.contains(&owner)) => None,
        // nobody owns it yet, or the owner doesn't have it loaded anymore
        _ => Some(true),
    }
}

/// See [`RelativeEntityUpdate`] for details.
///
/// Calling this function will have the same effect as using the Command, but
/// it's more performant than the Command.
pub fn should_apply_entity_update(
    commands: &mut Commands,
    partial_world: &mut PartialWorld,
    entity: Entity,
    entity_update_query: EntityUpdateQuery,
) -> bool {
    let client = partial_world.entity_infos.owner_entity;

    if Some(entity) == client {
        // if the entity owns this partial world, it's always allowed to update
        // itself
        return true;
    };

    let Ok((minecraft_entity_id, owner, local_entity, loaded_by)) = entity_update_query.get(entity)
    else {
        // this can happen when the entity despawns in the same Update that we
        // got a relative update for it
        debug!("called should_apply_entity_update on an entity with missing components {entity:?}");
        return false;
    };

    if local_entity.is_some() {
        // a client tried to update another client, which isn't allowed
        return false;
    }

    let Some(client) = client else {
        // a world without a client isn't shared with anyone
        return true;
    };

    match owns_updates(client, owner.copied(), loaded_by) {
        None => false,
        Some(false) => true,
        Some(true) => {
            if let Some(UpdatesOwner(previous)) = owner {
                debug!(
                    "{client:?} takes over the updates of entity {minecraft_entity_id:?} ({entity:?}) from {previous:?}"
                );
            }
            commands.entity(entity).insert(UpdatesOwner(client));
            true
        }
    }
}

impl EntityCommand for RelativeEntityUpdate {
    type Out = ();

    fn apply(self, mut entity_mut: EntityWorldMut) {
        let partial_world = self.partial_world.clone();
        let mut should_update = false;
        let entity = entity_mut.id();

        entity_mut.world_scope(|ecs| {
            as_system::<(Commands, EntityUpdateQuery)>(ecs, |(mut commands, query)| {
                should_update = should_apply_entity_update(
                    &mut commands,
                    &mut partial_world.write(),
                    entity,
                    query,
                );
            });
        });

        if should_update {
            (self.update)(&mut entity_mut);
        }
    }
}

/// A system that logs a warning if an entity has both [`UpdatesOwner`] and
/// [`LocalEntity`].
pub fn debug_detect_updates_owner_on_local_entities(
    query: Query<Entity, (With<LocalEntity>, With<UpdatesOwner>)>,
) {
    for entity in &query {
        warn!("Entity {entity:?} has both LocalEntity and UpdatesOwner");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn entities() -> (Entity, Entity, Entity) {
        let mut world = World::new();
        (
            world.spawn_empty().id(),
            world.spawn_empty().id(),
            world.spawn_empty().id(),
        )
    }

    #[test]
    fn the_first_client_to_get_an_update_owns_the_entity() {
        let (a, _, _) = entities();
        assert_eq!(owns_updates(a, None, None), Some(true));
    }

    #[test]
    fn only_the_owner_applies_updates_while_it_has_the_entity_loaded() {
        let (a, b, _) = entities();
        let loaded = LoadedBy(HashSet::from([a, b]));
        assert_eq!(
            owns_updates(a, Some(UpdatesOwner(a)), Some(&loaded)),
            Some(false)
        );
        assert_eq!(owns_updates(b, Some(UpdatesOwner(a)), Some(&loaded)), None);
    }

    #[test]
    fn another_client_takes_over_when_the_owner_unloads_the_entity() {
        let (a, b, c) = entities();
        let loaded = LoadedBy(HashSet::from([b, c]));
        assert_eq!(
            owns_updates(b, Some(UpdatesOwner(a)), Some(&loaded)),
            Some(true)
        );
    }

    #[test]
    fn an_entity_that_is_never_unloaded_keeps_its_owner() {
        let (a, b, _) = entities();
        assert_eq!(owns_updates(b, Some(UpdatesOwner(a)), None), None);
    }
}
