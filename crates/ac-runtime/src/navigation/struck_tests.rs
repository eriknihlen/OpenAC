//! What the client's own goal source says a body ran into, told from the id
//! the collision is registered under: an object the server placed, also one
//! that has left, or the world itself.

use ac_core::items::PublicWeenieFlags;
use ac_core::physics::PhysicsState;
use ac_nav::motor::{
    MoveBlock, MoveChannelSnapshot, MoveContact, MoveDirection, MoveHindrance, MoveObstacle,
    MovePace, MoveRequest, ScriptedMoveState,
};
use ac_nav::walk::{NavBlocker, NavGoalSource, NavStruck};
use ac_proto::{DeleteObject, Inbound, PublicWeenieDesc};

use super::place_floor_tests::{
    Client, FLOOR, LOW_ROOM, dungeon_with_tall_rooms, register_cylinder, v,
};
use crate::movement::move_block;
use crate::world::World;
use crate::world::tests::{create, named, stamps};

const CHARACTER: u32 = 0x5000_000A;
const THING: u32 = 0x7000_0D01;
/// The item type of a creature.
const CREATURE: u32 = 0x10;

/// The character in a room with one object the server placed 2 m east of
/// it, its collision registered unless `collides` is false.
fn room_with(weenie: PublicWeenieDesc, state: u32, collides: bool) -> (Client, u32) {
    let mut world = World::new();
    world.set_player(CHARACTER);
    world.apply(&named(CHARACTER, 1, "Me"));
    let mut message = create(THING, stamps(1, 1), None);
    if let Inbound::CreateObject(create) = &mut message {
        create.weenie = Some(weenie);
        create.physics.state = state;
    }
    world.apply(&message);
    let local_id = world.object(THING).expect("the object").key().local_id;
    let mut physics = dungeon_with_tall_rooms();
    if collides {
        register_cylinder(
            &mut physics,
            local_id,
            v(12.0, 10.0, FLOOR),
            0.5,
            2.0,
            LOW_ROOM,
            false,
        );
    }
    (Client::new(physics, world), local_id)
}

fn weenie(name: &str, item_type: u32, flags: PublicWeenieFlags) -> PublicWeenieDesc {
    PublicWeenieDesc {
        name: name.into(),
        item_type,
        object_description_flags: flags.bits(),
        ..PublicWeenieDesc::default()
    }
}

/// Another player, who moves and is not hostile.
fn player_weenie() -> PublicWeenieDesc {
    weenie("Bob", CREATURE, PublicWeenieFlags::PLAYER)
}

fn struck(client: &Client, entity_id: u32) -> NavBlocker {
    match client.goals().try_find_struck(entity_id) {
        NavStruck::Object(object) => object,
        other => panic!("not an object: {other:?}"),
    }
}

/// How a travel move blocked against `entity_id` is explained.
fn blocked_against(world: &World, direction: MoveDirection, entity_id: u32) -> MoveBlock {
    let progress = MoveChannelSnapshot {
        sequence: 1,
        state: ScriptedMoveState::Blocked,
        request: MoveRequest::new(direction, MovePace::Run, 5.0),
        hindrance: MoveHindrance {
            contact: Some(MoveContact {
                entity_id,
                cell_id: LOW_ROOM,
            }),
            server_corrections: 0,
        },
        ..MoveChannelSnapshot::default()
    };
    move_block(world, &progress).expect("a blocked move")
}

#[test]
fn a_struck_object_is_found_with_its_kind_and_the_room_it_takes() {
    let (client, id) = room_with(player_weenie(), 0, true);
    let other = struck(&client, id);
    assert_eq!((other.object_id, other.name.as_str()), (THING, "Bob"));
    assert!(other.moves && !other.hostile && !other.is_closed_door);
    assert_eq!(other.position.truncate(), v(12.0, 10.0, 0.0).truncate());
    assert_eq!(other.radius, 0.5);

    let drudge = weenie("Drudge", CREATURE, PublicWeenieFlags::ATTACKABLE);
    let (client, id) = room_with(drudge, 0, true);
    let drudge = struck(&client, id);
    assert!(drudge.moves && drudge.hostile);

    let (client, id) = room_with(weenie("Door", 0, PublicWeenieFlags::DOOR), 0, true);
    let door = struck(&client, id);
    assert!(door.is_closed_door && !door.moves);
}

/// An object that left in the meantime is still what the character ran
/// into, never a wall: it is named, and takes up no room. The move's own
/// line says the same.
#[test]
fn a_struck_object_that_has_left_is_named_and_is_not_a_wall() {
    let (mut client, id) = room_with(player_weenie(), 0, true);
    let (shadows, _) = client.physics.shadows_and_world();
    shadows.deregister(id);
    client.world.apply(&Inbound::DeleteObject(DeleteObject {
        guid: THING,
        instance_sequence: 1,
    }));
    assert!(client.world.object(THING).is_none(), "it has left");

    let gone = struck(&client, id);
    assert_eq!(gone.object_id, THING);
    assert_eq!(gone.radius, 0.0);
    assert!(!gone.moves && !gone.is_closed_door);
    assert_eq!(
        blocked_against(&client.world, MoveDirection::Forward, id).obstacle,
        Some(MoveObstacle::Object {
            guid: THING,
            name: gone.name
        })
    );
}

/// One that is still here but that nothing runs into any more: without
/// collision, or a door that has opened since.
#[test]
fn a_struck_object_nothing_runs_into_any_more_is_named_without_room() {
    let door = || weenie("Door", 0, PublicWeenieFlags::DOOR);
    for (state, collides) in [(0, false), (PhysicsState::ETHEREAL.bits(), true)] {
        let (client, id) = room_with(door(), state, collides);
        let door = struck(&client, id);
        assert_eq!((door.object_id, door.name.as_str()), (THING, "Door"));
        assert_eq!(door.radius, 0.0);
        assert!(!door.is_closed_door);
    }
}

#[test]
fn the_worlds_own_collision_is_geometry_and_an_id_nobody_has_is_unknown() {
    let (client, _) = room_with(PublicWeenieDesc::default(), 0, true);
    // The environment, a landblock's static, an interior static, scenery.
    for id in [0, 0xCA9B_4001, 0x4A9B_4001, 0x8A9B_4001] {
        assert_eq!(client.goals().try_find_struck(id), NavStruck::Geometry);
        assert_eq!(
            blocked_against(&client.world, MoveDirection::Forward, id).obstacle,
            Some(MoveObstacle::Geometry { cell_id: LOW_ROOM })
        );
    }
    assert_eq!(client.goals().try_find_struck(4242), NavStruck::Unknown);
    let unknown = blocked_against(&client.world, MoveDirection::Forward, 4242);
    assert_eq!(unknown.obstacle, Some(MoveObstacle::Unknown));
    assert_eq!(unknown.describe(), "");
}

/// What a turning body touches does not stop it and is not looked at, so a
/// blocked turn does not say it ran into nothing.
#[test]
fn a_blocked_turn_names_no_cause() {
    let turn = blocked_against(&World::new(), MoveDirection::TurnLeft, 0);
    assert_eq!(turn.obstacle, Some(MoveObstacle::Unknown));
    assert_eq!(turn.describe(), "");
}
