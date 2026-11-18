//! The rank ladder and role rules, written over a read-only [`RoleTable`]
//! view of a permissioned role table, so one copy of the rules answers for
//! both the Idea Chat chat tier's `Space` and Sigil's named-role group policy
//! (see docs/permissions.md and docs/e2ee-protocol.md §3 for the gates these
//! enforce).
//!
//! A view answers five questions — whether a user is the owner, the
//! everyone baseline, which roles a user holds (`None` for a user not in
//! the table), and a role's permissions and rank position — and nothing
//! else. Overwrites travel as the `allow` set a caller hands to
//! [`can_set_overwrite`]; where a channel's or service's overwrite map
//! lives belongs to the caller's own shape.
//!
//! The ladder: a lower `position` is more senior, and an act on a person or
//! a role only goes strictly down. The owner is the exception to every rule:
//! they hold everything, reach everyone, and are never a target — ownership
//! is transferred, not revoked.

use super::{ALL, Permission, PermissionSet, covers, expand, has, union};

/// A read-only view of a permissioned, ranked role table: who the owner is,
/// the everyone baseline, which roles a user holds (`None` for a user not in
/// the table), and a role's permissions and position (a lower position is
/// more senior). A channel's or service's per-role overwrites are not part
/// of the view: [`can_set_overwrite`] judges the `allow` set being written,
/// and where those live is the caller's shape to know.
pub trait RoleTable {
    /// What users and roles are keyed by in this table: UUIDs in a chat
    /// tier `Space`, names in a Sigil group policy.
    type Key: Clone;

    /// Whether `user` is the table's owner.
    fn owns(&self, user: &Self::Key) -> bool;

    /// The baseline every member holds whatever their roles say.
    fn everyone(&self) -> PermissionSet;

    /// The roles `user` holds, or `None` for a user who is not in the table.
    fn roles_held(&self, user: &Self::Key) -> Option<Vec<Self::Key>>;

    /// The permissions of a role; 0 for a role the table no longer has.
    fn role_permissions(&self, role: &Self::Key) -> PermissionSet;

    /// The rank position of a role, or `None` for a role the table no longer
    /// has. A lower position is more senior.
    fn role_position(&self, role: &Self::Key) -> Option<i32>;
}

/// A role's permissions: 0 for a role the table no longer has.
pub fn role_permissions<T: RoleTable>(table: &T, role: &T::Key) -> PermissionSet {
    table.role_permissions(role)
}

/// What `user` may do in the table: its baseline, then the union of the
/// permissions of the roles they hold. The owner holds everything whatever
/// roles they also carry, so no role can take their control away. `None`
/// for a user who is not in the table.
pub fn effective<T: RoleTable>(table: &T, user: &T::Key) -> Option<PermissionSet> {
    let Some(held) = table.roles_held(user) else { return None };
    if table.owns(user) {
        return Some(ALL);
    }
    Some(held.into_iter().fold(table.everyone(), |acc, role| union(acc, table.role_permissions(&role))))
}

/// Whether `user` may do `what` in the table.
pub fn can<T: RoleTable>(table: &T, user: &T::Key, what: Permission) -> bool {
    effective(table, user).is_some_and(|permissions| has(permissions, what))
}

/// The rank a user acts at: the position of their most senior role, or
/// `None` for someone holding no roles, who sits at the bottom of the
/// ladder.
pub fn top_position<T: RoleTable>(table: &T, user: &T::Key) -> Option<i32> {
    table.roles_held(user).and_then(|held|
        held
            .into_iter()
            .filter_map(|role| table.role_position(&role))
            .min())
}

/// Whether `user` may touch a role at `position`: the owner is exempt, and a
/// member reaches only roles strictly junior to their own top role.
pub fn reaches_role<T: RoleTable>(table: &T, user: &T::Key, position: i32) -> bool {
    table.owns(user)
        || top_position(table, user).is_some_and(|top| position > top)
}

/// Whether `actor` sits strictly above `target`, so the target is their
/// subordinate: the owner reaches everyone, a member with roles reaches those
/// whose top role is junior to their own and those with no roles, and a
/// member with no roles reaches nobody. Peers never reach each other.
pub fn reaches<T: RoleTable>(table: &T, actor: &T::Key, target: &T::Key) -> bool {
    table.owns(actor)
        || match (top_position(table, actor), top_position(table, target)) {
            (Some(a), Some(t)) => t > a,
            (Some(_), None) => true,
            (None, _) => false,
        }
}

/// Removing someone: the [`Permission::ManageMembers`] bit buys it (the owner
/// always may), and only below their own rank: a member can only reach those
/// under their top role. The target must be in the table, and the owner is
/// never a target — ownership is transferred, not revoked, so no role can
/// demote them.
pub fn can_moderate<T: RoleTable>(table: &T, actor: &T::Key, target: &T::Key) -> bool {
    table.roles_held(target).is_some()
        && !table.owns(target)
        && (table.owns(actor)
            || (can(table, actor, Permission::ManageMembers) && reaches(table, actor, target)))
}

/// Giving someone a role: [`Permission::ManageRoles`] buys it (the owner
/// always may), and only up to what the actor can already do — an actor
/// cannot hand out power they do not have. The target is the same one a
/// moderation act may touch: never the owner.
pub fn can_grant<T: RoleTable>(
    table: &T, actor: &T::Key, target: &T::Key, to: &T::Key,
) -> bool {
    can_moderate(table, actor, target)
        && can(table, actor, Permission::ManageRoles)
        && covers(effective(table, actor).unwrap_or(0), role_permissions(table, to))
        && table.role_position(to).is_some_and(|position| reaches_role(table, actor, position))
}

/// Setting several roles at once: the actor may moderate the target and
/// manage roles — clearing a user's roles is an act too — and every role
/// handed out passes [`can_grant`], so a batch cannot smuggle in power the
/// actor does not have.
pub fn can_set_roles<T: RoleTable>(
    table: &T, actor: &T::Key, target: &T::Key, roles: Vec<T::Key>,
) -> bool {
    can_moderate(table, actor, target)
        && can(table, actor, Permission::ManageRoles)
        && roles.into_iter().all(|to| can_grant(table, actor, target, &to))
}

/// Creating a role: [`Permission::ManageRoles`] buys it (the owner always
/// may), and the role cannot carry power the actor does not hold. A new role
/// sits at the bottom of the ladder, so hierarchy never blocks creating one.
pub fn can_author_role<T: RoleTable>(
    table: &T, actor: &T::Key, permissions: PermissionSet,
) -> bool {
    can(table, actor, Permission::ManageRoles)
        && covers(effective(table, actor).unwrap_or(0), expand(permissions))
}

/// Editing or deleting a role: [`Permission::ManageRoles`] buys it (the owner
/// always may), and the role sits at or below the actor's own rank. A role
/// the table no longer has reads as the top of the ladder, so it is nobody's
/// to edit except the owner's to keep.
pub fn can_edit_role<T: RoleTable>(table: &T, actor: &T::Key, role: &T::Key) -> bool {
    can(table, actor, Permission::ManageRoles)
        && reaches_role(table, actor, table.role_position(role).unwrap_or(0))
}

/// Banning someone: their table role's [`Permission::BanMembers`] bit buys
/// it (the owner always may) and only below their own rank, like any other
/// act on a member. Never the owner — they are moved by transfer.
pub fn can_ban<T: RoleTable>(table: &T, actor: &T::Key, target: &T::Key) -> bool {
    table.roles_held(target).is_some()
        && !table.owns(target)
        && (table.owns(actor)
            || (can(table, actor, Permission::BanMembers) && reaches(table, actor, target)))
}

/// Timing someone out: their table role's [`Permission::TimeoutMembers`]
/// bit buys it (the owner always may), below their own rank. The target must
/// be in the table, and never the owner.
pub fn can_timeout<T: RoleTable>(table: &T, actor: &T::Key, target: &T::Key) -> bool {
    table.roles_held(target).is_some()
        && !table.owns(target)
        && (table.owns(actor)
            || (can(table, actor, Permission::TimeoutMembers) && reaches(table, actor, target)))
}

/// Setting an overwrite on a role: the actor is the owner or holds
/// [`Permission::ManageChannelRoles`], the role belongs to the table and sits
/// strictly below the actor's top role — a manager rewrites what their own
/// rank cannot already decide — and the `allow` may carry only powers the
/// actor holds, so an overwrite cannot smuggle in reach. `deny` may carry
/// anything, since cutting powers one holds is never borrowing someone
/// else's. That the place takes overwrites at all — a space channel, a Sigil
/// service — belongs to the caller.
pub fn can_set_overwrite<T: RoleTable>(
    table: &T, actor: &T::Key, role: &T::Key, allow: PermissionSet,
) -> bool {
    (table.owns(actor) || can(table, actor, Permission::ManageChannelRoles))
        && table.role_position(role).is_some_and(|position| reaches_role(table, actor, position))
        && covers(effective(table, actor).unwrap_or(0), allow)
}

#[cfg(test)]
mod golden {
    use super::*;
    use crate::DEFAULT_EVERYONE;
    use std::collections::BTreeMap;

    struct Table {
        owner: i32,
        everyone: PermissionSet,
        members: BTreeMap<i32, Vec<i32>>,
        perms: BTreeMap<i32, PermissionSet>,
        positions: BTreeMap<i32, i32>,
    }

    impl RoleTable for Table {
        type Key = i32;

        fn owns(&self, user: &i32) -> bool {
            self.owner == *user
        }

        fn everyone(&self) -> PermissionSet {
            self.everyone
        }

        fn roles_held(&self, user: &i32) -> Option<Vec<i32>> {
            self.members.get(user).cloned()
        }

        fn role_permissions(&self, role: &i32) -> PermissionSet {
            *self.perms.get(role).unwrap_or(&0)
        }

        fn role_position(&self, role: &i32) -> Option<i32> {
            self.positions.get(role).copied()
        }
    }

    /// A synthetic table: roles `(id, permissions, position)` and members
    /// `(user, is_owner, [role ids])`. Test-only: a stand-in for a chat
    /// `Space` and a Sigil group policy, and neither of them — the gates
    /// must read the same rules wherever the table comes from.
    fn table(roles: &[(i32, PermissionSet, i32)], members: &[(i32, bool, Vec<i32>)]) -> Table {
        let owner: i32 = members.iter().find(|&(_, is_owner, _)| *is_owner).map(|&(u, _, _)| u).unwrap();
        Table {
            owner: owner,
            everyone: DEFAULT_EVERYONE,
            members: members.iter().map(|&(u, _, ref rs)| (u, rs.clone())).collect::<BTreeMap<_, _>>(),
            perms: roles.iter().map(|&(r, p, _)| (r, p)).collect::<BTreeMap<_, _>>(),
            positions: roles.iter().map(|&(r, _, pos)| (r, pos)).collect::<BTreeMap<_, _>>(),
        }
    }

    #[test]
    fn peers_never_reach_each_other() {
        let t = table(&[(7, Permission::ManageMembers.bit(), 1)],
                      &[(1, true, vec![]), (2, false, vec![7]), (3, false, vec![7])]);
        assert!(!reaches(&t, &2, &3), "two peers at the same rank reach neither way");
        assert!(!can_moderate(&t, &2, &3), "so one cannot remove the other");
    }

    #[test]
    fn a_member_holding_no_roles_reaches_nobody() {
        let t = table(&[(7, Permission::ManageMembers.bit() | Permission::BanMembers.bit(), 1)],
                      &[(1, true, vec![]), (2, false, vec![]), (3, false, vec![7])]);
        assert!(!reaches(&t, &2, &3), "no top role sits at the bottom and reaches nobody");
        assert!(!can_moderate(&t, &2, &3), "so it removes nobody");
        assert!(!can_ban(&t, &2, &3), "and bans nobody");
    }

    #[test]
    fn the_owner_reaches_everyone_and_is_never_a_target() {
        let t = table(&[(7, Permission::BanMembers.bit() | Permission::TimeoutMembers.bit(), 1)],
                      &[(1, true, vec![]), (2, false, vec![7]), (3, false, vec![])]);
        assert!(reaches(&t, &1, &2), "the owner reaches the ranked");
        assert!(reaches(&t, &1, &3), "and the roleless");
        assert!(can_timeout(&t, &1, &2), "the owner always times out");
        assert!(can_timeout(&t, &1, &3), "the roleless included");
        assert!(!can_ban(&t, &2, &1), "an admin cannot ban the owner: ownership is transferred, not revoked");
        assert!(!can_timeout(&t, &2, &1), "nor time them out");
    }

    #[test]
    fn a_role_cannot_carry_power_its_author_lacks() {
        let t = table(&[(7, Permission::ManageRoles.bit() | Permission::ViewChannel.bit(), 1)],
                      &[(1, true, vec![]), (2, false, vec![7])]);
        assert!(can_author_role(&t, &2, Permission::ViewChannel.bit()), "a role manager authors a role inside their own powers");
        assert!(!can_author_role(&t, &2, Permission::ManageRoles.bit() | Permission::BanMembers.bit()), "but not one carrying a bit they lack");
    }

    #[test]
    fn a_role_at_or_above_your_own_top_role_cannot_be_edited_or_granted() {
        let t = table(&[(7, Permission::ManageRoles.bit() | Permission::ManageMembers.bit(), 1),
                        (8, Permission::ManageMembers.bit(), 2)],
                      &[(1, true, vec![]), (2, false, vec![7]), (3, false, vec![8]), (4, false, vec![])]);
        assert!(!can_edit_role(&t, &2, &7), "a mod cannot edit their own role");
        assert!(can_edit_role(&t, &2, &8), "but one strictly below");
        assert!(!can_grant(&t, &2, &4, &7), "cannot grant their own role");
        assert!(can_grant(&t, &2, &4, &8), "a strictly junior role is the mod's to hand out");
    }

    #[test]
    fn the_admin_tag_grants_only_through_an_admin() {
        let t = table(&[(7, Permission::IsAdmin.bit(), 12),
                        (9, Permission::ManageRoles.bit() | Permission::ManageMembers.bit() | Permission::IsAdmin.bit(), 10),
                        (10, Permission::ViewChannel.bit(), 13),
                        (8, Permission::ManageRoles.bit() | Permission::ManageMembers.bit(), 11)],
                      &[(1, true, vec![]), (2, false, vec![9]), (3, false, vec![7]), (4, false, vec![]), (5, false, vec![8])]);
        assert!(can_grant(&t, &2, &4, &10), "the admin's tag expands its powers: it hands out a junior role");
        assert!(can_grant(&t, &2, &4, &7), "even a tagged one");
        assert!(can_grant(&t, &5, &4, &10), "an untagged member manages its rank and hands out an untagged junior role");
        assert!(!can_grant(&t, &5, &4, &7), "but the tag only moves through an admin: it cannot grant role 7");
        assert!(!can_grant(&t, &5, &4, &9), "nor the admin role it does not hold");
    }

    #[test]
    fn an_overwrite_allow_cannot_exceed_what_the_actor_holds() {
        let t = table(&[(7, Permission::ManageChannelRoles.bit() | Permission::ViewChannel.bit(), 3),
                        (6, Permission::ViewChannel.bit(), 4)],
                      &[(1, true, vec![]), (2, false, vec![7]), (3, false, vec![6])]);
        assert!(can_set_overwrite(&t, &2, &6, Permission::ViewChannel.bit()), "a manager restates a role below their reach with powers they hold");
        assert!(!can_set_overwrite(&t, &2, &6, Permission::ViewChannel.bit() | Permission::BanMembers.bit()), "but the allow cannot carry a power the actor lacks");
        assert!(!can_set_overwrite(&t, &2, &7, Permission::ViewChannel.bit()), "not even the manager's own role");
    }
}
