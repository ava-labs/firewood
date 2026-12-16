// Copyright (C) 2025, Ava Labs, Inc. All rights reserved.
// See the file LICENSE.md for licensing terms.

use firewood::api;
use firewood::api::ArcDynDbView;
use firewood::api::BoxKeyValueIter;
use firewood::api::DbView;
use firewood::api::HashKey;
use firewood::db::ReconstructibleView;
use firewood_metrics::MetricsContext;

use crate::CreateIteratorResult;
use crate::DatabaseHandle;
use crate::IteratorHandle;
use crate::metrics::MetricsContextExt;
use crate::reconstructed::ReconstructedHandle;

#[derive(Debug)]
pub struct RevisionHandle<'db> {
    view: ArcDynDbView,
    source: ReconstructibleView,
    metrics_context: MetricsContext,
    handle: &'db DatabaseHandle,
}

impl<'db> RevisionHandle<'db> {
    /// Creates a new revision handle for the provided database view.
    pub(crate) fn new(
        source: ReconstructibleView,
        metrics_context: MetricsContext,
        handle: &'db DatabaseHandle,
    ) -> RevisionHandle<'db> {
        RevisionHandle {
            view: source.view(),
            source,
            metrics_context,
            handle,
        }
    }

    /// Creates an iterator on the revision starting from the given key.
    #[must_use]
    #[expect(clippy::missing_panics_doc)]
    pub fn iter_from(&self, first_key: Option<&[u8]>) -> CreateIteratorResult<'_> {
        let it = self
            .view
            .iter_option(first_key)
            .expect("infallible; see issue #1329");
        CreateIteratorResult(IteratorHandle::new(
            self.view.clone(),
            it,
            self.metrics_context(),
        ))
    }

    /// Reconstruct this revision with a batch of operations.
    ///
    /// # Errors
    ///
    /// Returns an error if reconstruction fails.
    pub fn reconstruct(
        &self,
        values: impl api::IntoBatchIter,
    ) -> Result<ReconstructedHandle<'db>, api::Error> {
        let reconstructed = self.handle.reconstruct_from_view(&self.source, values)?;
        Ok(ReconstructedHandle::new(reconstructed, self.handle))
    }
}

impl DbView for RevisionHandle<'_> {
    type Iter<'view>
        = BoxKeyValueIter<'view>
    where
        Self: 'view;

    fn node_hash_algorithm(&self) -> firewood::NodeHashAlgorithm {
        self.view.node_hash_algorithm()
    }

    fn root_hash(&self) -> Option<HashKey> {
        self.view.root_hash()
    }

    fn val<K: api::KeyType>(&self, key: K) -> Result<Option<firewood::Value>, api::Error> {
        self.view.val(key.as_ref())
    }

    fn single_key_proof<K: api::KeyType>(&self, key: K) -> Result<api::FrozenProof, api::Error> {
        self.view.single_key_proof(key.as_ref())
    }

    fn range_proof<K: api::KeyType>(
        &self,
        first_key: Option<K>,
        last_key: Option<K>,
        limit: Option<std::num::NonZeroUsize>,
    ) -> Result<api::FrozenRangeProof, api::Error> {
        self.view.range_proof(
            first_key.as_ref().map(AsRef::as_ref),
            last_key.as_ref().map(AsRef::as_ref),
            limit,
        )
    }

    fn iter_option<K: api::KeyType>(
        &self,
        first_key: Option<K>,
    ) -> Result<Self::Iter<'_>, api::Error> {
        self.view.iter_option(first_key.as_ref().map(AsRef::as_ref))
    }

    fn dump_to_string(&self) -> Result<String, api::Error> {
        self.view.dump_to_string()
    }
}

#[derive(Debug)]
pub struct GetRevisionResult<'db> {
    pub handle: RevisionHandle<'db>,
    pub root_hash: HashKey,
}

impl crate::MetricsContextExt for RevisionHandle<'_> {
    fn metrics_context(&self) -> Option<MetricsContext> {
        Some(self.metrics_context.clone())
    }
}
