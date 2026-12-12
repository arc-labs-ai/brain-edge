//! Identity + capability verbs: whoami / capabilities.

// The DTOs below mirror the HTTP contract one-for-one: the JSON field names are
// the API, and `tools/http_manifest.py` emits every one of them — with its type
// and serde attributes — into `contract/http-routes.json`, which the three SDK
// clients are checked against. A doc comment on each of ~312 fields would
// restate the field name; the ones that carry meaning beyond their name have
// one written below.
#![allow(missing_docs)]

use brain_db_sdk::ConnectionInfo;
use brain_db_sdk::wire::types::{GetCapabilitiesResponse, SpacePermissions, permissions};
use serde::Serialize;

use crate::port::ResolvedCredential;

use super::uuid_string;

/// `GET /v1/whoami` response — the identity Brain resolved from the credential.
///
/// A space is reported only by the names the deployment addresses it with;
/// Brain's own storage id for it never appears on this surface.
#[derive(Debug, Serialize)]
pub struct WhoamiDto {
    pub namespace: String,
    /// The id the deployment names the caller's space by; a request may send
    /// it back to address the same space. On the hosted gateway it is the
    /// control-plane space id; on a self-host edge it is the name the key
    /// binds its space by.
    pub space_id: String,
    /// The space's human-readable name, which addresses it as well: the slug
    /// on the hosted gateway. A self-host deployment has no slugs, so there
    /// the space's name is its id and `space` equals `space_id`. Never null.
    pub space: String,
    pub permissions: PermissionsDto,
}

/// The resolved permission flags.
#[derive(Debug, Serialize)]
pub struct PermissionsDto {
    pub can_encode: bool,
    pub can_recall: bool,
    pub can_plan: bool,
    pub can_reason: bool,
    pub can_forget: bool,
    pub can_admin: bool,
    /// Authorizes the operations that move a claim's currency — on this
    /// surface, `POST /v1/statements/{id}/retract`.
    ///
    /// Necessary and not sufficient: each such operation also requires the
    /// acting identity's trust tier to be at least the highest tier present
    /// in the contest, which a connection-level flag cannot express. A caller
    /// holding it can still be refused a particular statement.
    pub can_resolve: bool,
}

impl From<SpacePermissions> for PermissionsDto {
    fn from(p: SpacePermissions) -> Self {
        Self {
            can_encode: p.can_encode,
            can_recall: p.can_recall,
            can_plan: p.can_plan,
            can_reason: p.can_reason,
            can_forget: p.can_forget,
            can_admin: p.can_admin,
            can_resolve: p.can_resolve,
        }
    }
}

impl WhoamiDto {
    /// Who the caller turned out to be, for the deployment that is serving
    /// them.
    ///
    /// Self-host answers from the connection, which *is* the tenant, naming
    /// its space as its key does. The hosted gateway multiplexes every tenant
    /// over one service principal, so answering from the connection there
    /// would tell a tenant it is the gateway — wrong namespace, wrong space,
    /// and a permission set far wider than it holds. Under `act_as` the
    /// identity is the delegated one and the permissions are what Brain will
    /// actually enforce for it.
    ///
    /// `slug` is the name the resolver gives the space, if the deployment has
    /// one; otherwise the space is named by its id.
    #[must_use]
    pub fn for_identity(
        ident: &ResolvedCredential,
        connection: &ConnectionInfo,
        slug: Option<String>,
    ) -> Self {
        let space_id = ident.public_space_id(&uuid_string(&ident.space_id(connection)));
        let space = slug.unwrap_or_else(|| space_id.clone());
        let (namespace, permissions) = match ident.act_as.as_ref() {
            Some(act_as) => (
                act_as.namespace.clone(),
                SpacePermissions::from_bits(permissions::delegated(
                    connection.permissions.to_bits(),
                    act_as.grant,
                )),
            ),
            None => (connection.namespace.clone(), connection.permissions),
        };
        Self {
            namespace,
            space_id,
            space,
            permissions: PermissionsDto::from(permissions),
        }
    }
}

/// `GET /v1/capabilities` response — what the connected shard supports.
#[derive(Debug, Serialize)]
pub struct CapabilitiesDto {
    pub rerank: bool,
    pub llm_extractor: bool,
    pub classifier_extractor: bool,
    pub pattern_extractor: bool,
    pub schema_namespaces: Vec<String>,
    pub vector_dim: u16,
}

impl From<GetCapabilitiesResponse> for CapabilitiesDto {
    fn from(r: GetCapabilitiesResponse) -> Self {
        let c = r.capabilities;
        Self {
            rerank: c.rerank,
            llm_extractor: c.llm_extractor,
            classifier_extractor: c.classifier_extractor,
            pattern_extractor: c.pattern_extractor,
            schema_namespaces: c.schema_namespaces,
            vector_dim: c.vector_dim,
        }
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    use brain_db_sdk::wire::types::{AuthMethod, Capabilities, ServerFeatures, SpacePermissions};

    fn sample_connection(space_id: [u8; 16]) -> ConnectionInfo {
        ConnectionInfo {
            space_id,
            server_id: "mock-brain".into(),
            chosen_version: 1,
            connection_id: [0xAB; 16],
            bound_shard_id: 0,
            permissions: SpacePermissions {
                can_encode: true,
                can_recall: true,
                can_plan: false,
                can_reason: false,
                can_forget: true,
                can_admin: false,
                can_act_as: false,
                can_resolve: false,
            },
            namespace: "acme".into(),
            space_name: None,
            server_features: ServerFeatures {
                max_payload_size: 1 << 20,
                max_concurrent_streams: 64,
                idle_timeout_seconds: 300,
                auth_methods: vec![AuthMethod::Token],
            },
        }
    }

    fn own_key(key_space: Option<&str>) -> ResolvedCredential {
        ResolvedCredential {
            credential: "brain_tenant_key".into(),
            tenant: None,
            act_as: None,
            key_space: key_space.map(Into::into),
        }
    }

    fn delegated(space: &str) -> ResolvedCredential {
        ResolvedCredential {
            credential: "service-principal".into(),
            tenant: None,
            act_as: Some(brain_db_sdk::wire::types::ActAs {
                namespace: "acme".into(),
                space: space.into(),
                subject: String::new(),
                grant: permissions::STANDARD_SPACE,
            }),
            key_space: None,
        }
    }

    /// A key bound by storage id alone has no other name: its id names the
    /// space, and the key's own permissions are reported.
    #[test]
    fn a_key_bound_by_storage_id_is_named_by_that_id() {
        let mut space_id = [0u8; 16];
        space_id[0] = 0x11;
        space_id[15] = 0x2a;
        let dto = WhoamiDto::for_identity(&own_key(None), &sample_connection(space_id), None);

        assert_eq!(dto.namespace, "acme");
        assert_eq!(dto.space_id, "11000000-0000-0000-0000-00000000002a");
        assert_eq!(dto.space, dto.space_id);

        assert!(dto.permissions.can_encode);
        assert!(dto.permissions.can_recall);
        assert!(!dto.permissions.can_plan);
        assert!(!dto.permissions.can_reason);
        assert!(dto.permissions.can_forget);
        assert!(!dto.permissions.can_admin);
        // RESOLVE is in no permission bundle, so an ordinary writing key does
        // not carry it and `POST /v1/statements/{id}/retract` is refused.
        assert!(!dto.permissions.can_resolve);
    }

    /// Under delegation the space is reported by the id the deployment
    /// addresses it with and by its slug; Brain's derived id never appears.
    #[test]
    fn a_delegated_whoami_reports_the_deployment_space_id_and_slug() {
        use brain_db_sdk::derive_space_id;

        let space = "01a2535d-6c45-70e3-9625-720c51f0f3cd";
        let dto = WhoamiDto::for_identity(
            &delegated(space),
            &sample_connection([0u8; 16]),
            Some("notes".into()),
        );

        assert_eq!(dto.namespace, "acme");
        assert_eq!(dto.space_id, space);
        assert_eq!(dto.space, "notes");
        let json = serde_json::to_string(&dto).unwrap();
        assert!(
            !json.contains(&uuid_string(&derive_space_id("acme", space))),
            "Brain's storage id leaked: {json}"
        );
        assert!(!json.contains("brain_space_id"), "{json}");
    }

    /// A key bound by name reports its space exactly as a delegated request
    /// naming that space does, with `space` equal to `space_id` where the
    /// deployment has no slug.
    #[test]
    fn a_key_bound_by_name_reports_the_name_it_shares_with_delegation() {
        use brain_db_sdk::derive_space_id;

        let space = "01a26961-64f5-7c00-bb01-0def32cfc36b";
        let storage = derive_space_id("acme", space);
        let dto = WhoamiDto::for_identity(&own_key(Some(space)), &sample_connection(storage), None);

        assert_eq!(dto.namespace, "acme");
        assert_eq!(dto.space_id, space);
        assert_eq!(dto.space, space);
        assert!(!dto.permissions.can_admin);
        assert!(dto.permissions.can_encode);

        let hosted =
            WhoamiDto::for_identity(&delegated(space), &sample_connection([0u8; 16]), None);
        assert_eq!(hosted.space_id, dto.space_id);
        assert_eq!(hosted.space, dto.space);
    }

    #[test]
    fn capabilities_dto_maps_every_flag() {
        let dto = CapabilitiesDto::from(GetCapabilitiesResponse {
            capabilities: Capabilities {
                rerank: true,
                llm_extractor: false,
                classifier_extractor: true,
                pattern_extractor: true,
                schema_namespaces: vec!["brain".into(), "people".into()],
                vector_dim: 384,
            },
        });
        assert!(dto.rerank);
        assert!(!dto.llm_extractor);
        assert!(dto.classifier_extractor);
        assert!(dto.pattern_extractor);
        assert_eq!(dto.schema_namespaces, vec!["brain", "people"]);
        assert_eq!(dto.vector_dim, 384);
    }
}
