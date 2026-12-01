//! Authorisation model: roles, device scopes and the authenticated [`Principal`].

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ids::{DeviceId, UserId};

string_enum! {
    /// User role (DESIGN.md §10 "Authorisation"). Ordered: `viewer < editor < admin`.
    pub enum Role {
        /// Read-only access to the library.
        Viewer => "viewer",
        /// Read and modify the library, upload.
        Editor => "editor",
        /// Everything, including user administration.
        Admin => "admin",
    }
}

string_enum! {
    /// What a paired device's access token may do (DESIGN.md §10 "Device scope").
    /// Devices get `upload` + `sync` by default.
    pub enum DeviceScope {
        /// Create and resume uploads (`/uploads*`).
        Upload => "upload",
        /// Send sync deltas and read sync state (`/sync/*`), limited to media linked
        /// to the device through `asset_links`.
        Sync => "sync",
        /// Read and modify the library with the owning user's role, like a browser
        /// session. Never granted by default.
        Library => "library",
        /// Phone people linking only: list people (id, name, cover), create and remove
        /// the device's own person links, upload reference faces and read contact
        /// matches. Not part of the default set unless the server configuration says
        /// so (`sync.people_scope_by_default`).
        People => "people",
    }
}

string_enum! {
    /// Client platform of a paired device.
    pub enum Platform {
        /// Android app.
        Android => "android",
        /// iOS app.
        Ios => "ios",
        /// Anything else (scripts, desktop uploaders).
        Other => "other",
    }
}

/// The set of scopes held by a device. Serialised as a sorted JSON array.
pub type DeviceScopes = BTreeSet<DeviceScope>;

/// The default scopes of a freshly paired device.
pub fn default_device_scopes() -> DeviceScopes {
    [DeviceScope::Upload, DeviceScope::Sync]
        .into_iter()
        .collect()
}

/// The device half of a [`Principal`] authenticated by a DPoP-bound access token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DevicePrincipal {
    /// The device.
    pub id: DeviceId,
    /// Scopes granted to the device.
    pub scopes: DeviceScopes,
}

/// Who is making a request (DESIGN.md §3.1): a user, optionally acting through a
/// paired device.
///
/// * Browser session: `device = None`; access is governed by `role`.
/// * Device token: `device = Some(..)`; access is governed by the device's scopes, and
///   the owning user's `role` caps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Principal {
    /// The user (owner of the device, for device tokens).
    pub user_id: UserId,
    /// The user's role.
    pub role: Role,
    /// Set when the request is authenticated by a device access token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<DevicePrincipal>,
}

impl Principal {
    /// Library access with at least `min` role. Device tokens qualify only with the
    /// [`DeviceScope::Library`] scope.
    pub fn allows_role(&self, min: Role) -> bool {
        self.role >= min
            && self
                .device
                .as_ref()
                .is_none_or(|d| d.scopes.contains(&DeviceScope::Library))
    }

    /// Device-scoped operation (`upload`, `sync`). A device needs the scope; a browser
    /// session qualifies as an editor or admin. Either way the user must be at least an
    /// editor, because these operations modify the library.
    pub fn allows_scope(&self, scope: DeviceScope) -> bool {
        self.role >= Role::Editor
            && self
                .device
                .as_ref()
                .is_none_or(|d| d.scopes.contains(&scope))
    }

    /// Whether this is an interactive (browser session) principal.
    pub fn is_session(&self) -> bool {
        self.device.is_none()
    }

    /// Library access with at least `min` role ([`Principal::allows_role`]), or a
    /// device holding `scope` whose user has at least `min` role (narrow device
    /// routes such as the people links of [`DeviceScope::People`]).
    pub fn allows_role_or_scope(&self, min: Role, scope: DeviceScope) -> bool {
        self.allows_role(min)
            || (self.role >= min
                && self
                    .device
                    .as_ref()
                    .is_some_and(|d| d.scopes.contains(&scope)))
    }

    /// The calling device, when the request is authenticated by a device token.
    pub fn device_id(&self) -> Option<DeviceId> {
        self.device.as_ref().map(|d| d.id)
    }

    /// Which media this principal may know about: administrators (also through a
    /// device) see hidden items, everybody else does not.
    pub fn visibility(&self) -> Visibility {
        if self.role == Role::Admin {
            Visibility::All
        } else {
            Visibility::NotHidden
        }
    }
}

/// Which media a caller may know about. Hidden media exist only for administrators:
/// for everybody else they are absent from listings and aggregates, and addressing one
/// by id is answered exactly as for an id that does not exist.
///
/// Library operations take it as a required parameter; jobs, the CLI and other
/// internal callers pass [`Visibility::All`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Visibility {
    /// Every item, hidden ones included.
    All,
    /// Items that are not hidden.
    NotHidden,
}

impl Visibility {
    /// Whether hidden items are visible.
    pub fn sees_hidden(self) -> bool {
        self == Visibility::All
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(role: Role) -> Principal {
        Principal {
            user_id: UserId(1),
            role,
            device: None,
        }
    }

    fn device(role: Role, scopes: &[DeviceScope]) -> Principal {
        Principal {
            device: Some(DevicePrincipal {
                id: DeviceId(7),
                scopes: scopes.iter().copied().collect(),
            }),
            ..user(role)
        }
    }

    #[test]
    fn only_admins_see_hidden_media() {
        assert_eq!(user(Role::Admin).visibility(), Visibility::All);
        assert_eq!(
            device(Role::Admin, &[DeviceScope::Library]).visibility(),
            Visibility::All
        );
        for role in [Role::Viewer, Role::Editor] {
            assert_eq!(user(role).visibility(), Visibility::NotHidden);
            assert_eq!(
                device(role, &[DeviceScope::Library]).visibility(),
                Visibility::NotHidden
            );
        }
    }

    #[test]
    fn role_order() {
        assert!(Role::Viewer < Role::Editor && Role::Editor < Role::Admin);
    }

    #[test]
    fn session_rules() {
        assert!(user(Role::Viewer).allows_role(Role::Viewer));
        assert!(!user(Role::Viewer).allows_role(Role::Editor));
        assert!(!user(Role::Viewer).allows_scope(DeviceScope::Upload));
        assert!(user(Role::Editor).allows_scope(DeviceScope::Upload));
        assert!(user(Role::Admin).allows_role(Role::Admin));
    }

    #[test]
    fn device_rules() {
        let d = device(Role::Admin, &[DeviceScope::Upload, DeviceScope::Sync]);
        assert!(
            !d.allows_role(Role::Viewer),
            "default device cannot read the library"
        );
        assert!(d.allows_scope(DeviceScope::Upload));
        assert!(!d.allows_scope(DeviceScope::Library));
        let lib = device(Role::Editor, &[DeviceScope::Library]);
        assert!(lib.allows_role(Role::Editor));
        assert!(!lib.allows_role(Role::Admin));
        assert!(!lib.allows_scope(DeviceScope::Upload));
        let viewer_dev = device(Role::Viewer, &[DeviceScope::Upload]);
        assert!(!viewer_dev.allows_scope(DeviceScope::Upload));
    }

    #[test]
    fn people_scope_rules() {
        let p = device(Role::Editor, &[DeviceScope::Upload, DeviceScope::People]);
        assert!(
            !p.allows_role(Role::Viewer),
            "people does not read the library"
        );
        assert!(p.allows_role_or_scope(Role::Viewer, DeviceScope::People));
        assert!(p.allows_role_or_scope(Role::Editor, DeviceScope::People));
        assert!(!p.allows_role_or_scope(Role::Admin, DeviceScope::People));
        assert!(
            !device(Role::Editor, &[DeviceScope::Sync])
                .allows_role_or_scope(Role::Viewer, DeviceScope::People)
        );
        assert!(user(Role::Viewer).allows_role_or_scope(Role::Viewer, DeviceScope::People));
        assert!(!user(Role::Viewer).allows_role_or_scope(Role::Editor, DeviceScope::People));
        assert_eq!(p.device_id(), Some(DeviceId(7)));
    }

    #[test]
    fn principal_serde() {
        let d = device(Role::Editor, &[DeviceScope::Sync, DeviceScope::Upload]);
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(v["device"]["scopes"], serde_json::json!(["upload", "sync"]));
        assert_eq!(serde_json::from_value::<Principal>(v).unwrap(), d);
    }
}
