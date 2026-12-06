//! Our own MongoDB collections inside the Stoat database.
//!
//! Kept separate from revolt-database's model layer on purpose: fewer merge
//! conflicts with upstream, and these collections are entirely ours.

use futures::TryStreamExt;
use mongodb::bson::{doc, from_document, to_document, Document};
use mongodb::options::IndexOptions;
use mongodb::{Client, Collection, IndexModel};
use serde::de::DeserializeOwned;
use serde::Serialize;

pub const COL_PROVIDERS: &str = "e7_providers";
pub const COL_NETWORKS: &str = "e7_networks";
pub const COL_MESH: &str = "e7_meshes";
pub const COL_MESH_MEMBERS: &str = "e7_mesh_members";
pub const COL_RUNTIMES: &str = "e7_runtimes";
pub const COL_RUNTIME_HISTORY: &str = "e7_runtimes_history";
/// Single document (id `config`): instance brand + configurable links, see `crate::config`.
pub const COL_SETTINGS: &str = "e7_settings";

#[derive(Clone)]
pub struct Store {
    db: mongodb::Database,
}

impl Store {
    /// Wrap Stoat's Mongo connection (same client, same "revolt" database).
    pub fn new(db: &revolt_database::Database) -> Option<Self> {
        match db {
            revolt_database::Database::MongoDb(mongo) => Some(Self { db: mongo.db() }),
            _ => None,
        }
    }

    pub fn from_client(client: Client, name: &str) -> Self {
        Self {
            db: client.database(name),
        }
    }

    fn col(&self, name: &str) -> Collection<Document> {
        self.db.collection::<Document>(name)
    }

    /// Unique indexes + resync subnet pools from live networks.
    pub async fn init(&self) -> Result<(), String> {
        for (collection, keys) in [
            (COL_NETWORKS, doc! { "room_id": 1 }),
            (COL_MESH, doc! { "channel_id": 1 }),
            (COL_MESH_MEMBERS, doc! { "channel_id": 1, "user_id": 1 }),
            (COL_PROVIDERS, doc! { "name": 1 }),
            (COL_RUNTIMES, doc! { "name": 1, "platform": 1 }),
        ] {
            let index = IndexModel::builder()
                .keys(keys)
                .options(IndexOptions::builder().unique(true).build())
                .build();
            self.col(collection)
                .create_index(index)
                .await
                .map_err(|e| format!("index {collection}: {e}"))?;
        }

        // Older builds created a unique index on server_id, which wrongly limited
        // servers to a single mesh channel. Drop it; channel_id (_id) is unique anyway.
        let _ = self.col(COL_MESH).drop_index("server_id_1").await;

        let networks: Vec<revolt_rooms::model::NetworkHandle> =
            self.list(COL_NETWORKS, doc! {}).await?;
        for network in &networks {
            if let (Some(cidr), Some(subnet)) = (network.pool_cidr.as_deref(), network.subnet.as_deref()) {
                if let Ok(pool) = revolt_rooms::pool::SubnetPool::shared(cidr) {
                    pool.mark_used(subnet);
                }
            }
        }
        Ok(())
    }

    /// Upsert by id (stored as _id).
    pub async fn put<T: Serialize>(&self, collection: &str, id: &str, value: &T) -> Result<(), String> {
        let mut document = to_document(value).map_err(|e| format!("serialise {collection}: {e}"))?;
        document.insert("_id", id);
        self.col(collection)
            .replace_one(doc! { "_id": id }, document)
            .upsert(true)
            .await
            .map_err(|e| format!("put {collection}/{id}: {e}"))?;
        Ok(())
    }

    pub async fn get<T: DeserializeOwned>(&self, collection: &str, id: &str) -> Result<Option<T>, String> {
        let document = self
            .col(collection)
            .find_one(doc! { "_id": id })
            .await
            .map_err(|e| format!("get {collection}/{id}: {e}"))?;
        document
            .map(|d| from_document::<T>(d).map_err(|e| format!("deserialise {collection}/{id}: {e}")))
            .transpose()
    }

    pub async fn list<T: DeserializeOwned>(&self, collection: &str, filter: Document) -> Result<Vec<T>, String> {
        let cursor = self
            .col(collection)
            .find(filter)
            .await
            .map_err(|e| format!("list {collection}: {e}"))?;
        let documents: Vec<Document> = cursor
            .try_collect()
            .await
            .map_err(|e| format!("cursor {collection}: {e}"))?;
        documents
            .into_iter()
            .map(|d| from_document::<T>(d).map_err(|e| format!("deserialise {collection}: {e}")))
            .collect()
    }

    pub async fn delete(&self, collection: &str, id: &str) -> Result<u64, String> {
        let result = self
            .col(collection)
            .delete_one(doc! { "_id": id })
            .await
            .map_err(|e| format!("delete {collection}/{id}: {e}"))?;
        Ok(result.deleted_count)
    }
}
