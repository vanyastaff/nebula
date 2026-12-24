//! A config field whose options are listed with a credential: the kind is
//! admitted only when one of its slots takes that credential.

use nebula_credential::{BearerTokenCredential, Component, Metadata, WithCredential, kind};
use nebula_metadata::MetadataBuildError;
use nebula_resource::{
    CredentialSlot, Error, KindActivator, Resident, Resource, ResourceAdmissionError,
    ResourceConfig, ResourceContext, ResourceFactory, resource::Provider,
    topology::ResidentProvider,
};
use nebula_schema::{
    LoaderContext, LoaderResult, OptionSource, Schema, SelectOption, ValidationError,
};

struct Databases;

impl OptionSource for Databases {
    type Access = WithCredential<BearerTokenCredential>;
    const KEY: &'static str = "test.databases";

    async fn load(
        _: LoaderContext<Self::Access>,
    ) -> Result<LoaderResult<SelectOption>, ValidationError> {
        Ok(vec![].into())
    }
}

#[derive(Clone, Schema, serde::Deserialize)]
struct ClusterConfig {
    #[property(options(source = Databases))]
    database: String,
}

impl ResourceConfig for ClusterConfig {
    fn fingerprint(&self) -> u64 {
        self.database.len() as u64
    }
}

#[derive(Resource)]
struct Cluster {
    #[credential(key = "login")]
    login: CredentialSlot<BearerTokenCredential>,
}

#[derive(Resource)]
struct OpenCluster;

macro_rules! cluster {
    ($name:ident, $key:literal) => {
        impl Component for $name {
            type Kind = kind::Resource;
            type Config = ClusterConfig;

            const KEY: &'static str = $key;

            fn metadata() -> Metadata {
                Metadata::new(nebula_resource::metadata_name!("Cluster"), "")
            }
        }

        #[async_trait::async_trait]
        impl Provider for $name {
            type Instance = ();
            type Topology = Resident<Self>;

            async fn create(&self, _: &ClusterConfig, _: &ResourceContext) -> Result<(), Error> {
                Ok(())
            }
        }

        impl ResidentProvider for $name {}
    };
}

cluster!(Cluster, "test.cluster");
cluster!(OpenCluster, "test.open_cluster");

#[test]
fn a_config_source_needs_a_slot_for_its_credential() {
    let cluster = KindActivator::configurable(|| Cluster {
        login: CredentialSlot::<BearerTokenCredential>::empty(),
    });
    cluster
        .definition()
        .expect("the slot gives the source its token");

    let open = KindActivator::configurable(|| OpenCluster);
    let refused = open.definition().expect_err("there is no slot");
    let ResourceAdmissionError::Definition(MetadataBuildError::Schema(report)) = refused else {
        panic!("the schema is what is refused: {refused:?}");
    };
    let codes: Vec<_> = report.errors().map(ValidationError::code).collect();
    assert_eq!(codes, ["loader.no_credential_slot"]);
}
