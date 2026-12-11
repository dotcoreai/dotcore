//! Revisioned deployment current records in a site store or node store snapshot.
//!
//! Each owner's current records live in one section of the snapshot, one per deployment, sorted
//! by deployment identity. A write names the record revision it expects, so a writer working from
//! a stale read is refused instead of overwriting a newer record, and every accepted write
//! advances both the record's revision and the snapshot's storage revision.

use dotcore_proto::dotcore::{
    application::v1::CurrentApplicationDeployment, model::v1::CurrentModelDeployment,
};

use super::{StoreError, StoredCurrentState};

/// One deployment's current record, held in its owner's section of a stored snapshot.
pub trait CurrentRecord: Sized {
    /// The deployment the record describes; a section holds at most one record per deployment.
    fn deployment_id(&self) -> &str;

    /// The revision of this record, advanced by every accepted write.
    fn record_revision(&self) -> u64;

    fn set_record_revision(&mut self, revision: u64);

    /// The section of `state` holding this kind of record.
    fn records_mut<S: StoredCurrentState>(state: &mut S) -> &mut Vec<Self>;
}

/// The revisions one accepted record write leaves: the snapshot's and the record's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordMutation {
    pub storage_revision: u64,
    pub record_revision: u64,
}

/// Inserts `record` when `expected` is none, or replaces the stored record whose revision is
/// `expected`, then advances the record and storage revisions. A first record gets revision 1.
pub fn upsert_record<S: StoredCurrentState, R: CurrentRecord>(
    state: &mut S,
    mut record: R,
    expected: Option<u64>,
) -> Result<RecordMutation, StoreError> {
    let records = R::records_mut(state);
    let position = records
        .iter()
        .position(|current| current.deployment_id() == record.deployment_id());
    let record_revision = match (position, expected) {
        (None, None) => 1,
        (Some(index), Some(expected)) if records[index].record_revision() == expected => {
            StoreError::next_revision(expected)?
        }
        (Some(_), None) => return Err(StoreError::AlreadyExists),
        (None, Some(_)) => return Err(StoreError::NotFound),
        (Some(_), Some(_)) => return Err(StoreError::RevisionConflict),
    };
    record.set_record_revision(record_revision);
    match position {
        Some(index) => records[index] = record,
        None => records.push(record),
    }
    sort_records(records);
    let storage_revision = advance_storage_revision(state)?;
    Ok(RecordMutation {
        storage_revision,
        record_revision,
    })
}

/// Removes the record of `deployment_id` when its revision is `expected`, then advances the
/// storage revision. The mutation reports the removed record's revision.
pub fn remove_record<S: StoredCurrentState, R: CurrentRecord>(
    state: &mut S,
    deployment_id: &str,
    expected: u64,
) -> Result<RecordMutation, StoreError> {
    let records = R::records_mut(state);
    let index = records
        .iter()
        .position(|current| current.deployment_id() == deployment_id)
        .ok_or(StoreError::NotFound)?;
    if records[index].record_revision() != expected {
        return Err(StoreError::RevisionConflict);
    }
    records.remove(index);
    let storage_revision = advance_storage_revision(state)?;
    Ok(RecordMutation {
        storage_revision,
        record_revision: expected,
    })
}

/// Keeps a section in deployment identity order, the order every write leaves it in.
pub fn sort_records<R: CurrentRecord>(records: &mut [R]) {
    records.sort_by(|left, right| left.deployment_id().cmp(right.deployment_id()));
}

/// Advances the snapshot's storage revision and returns the new one.
pub fn advance_storage_revision<S: StoredCurrentState>(state: &mut S) -> Result<u64, StoreError> {
    let revision = state.storage_revision_mut();
    *revision = StoreError::next_revision(*revision)?;
    Ok(*revision)
}

impl CurrentRecord for CurrentModelDeployment {
    fn deployment_id(&self) -> &str {
        &self.model_deployment_id
    }

    fn record_revision(&self) -> u64 {
        self.record_revision
    }

    fn set_record_revision(&mut self, revision: u64) {
        self.record_revision = revision;
    }

    fn records_mut<S: StoredCurrentState>(state: &mut S) -> &mut Vec<Self> {
        state.model_deployments_mut()
    }
}

impl CurrentRecord for CurrentApplicationDeployment {
    fn deployment_id(&self) -> &str {
        &self.application_deployment_id
    }

    fn record_revision(&self) -> u64 {
        self.record_revision
    }

    fn set_record_revision(&mut self, revision: u64) {
        self.record_revision = revision;
    }

    fn records_mut<S: StoredCurrentState>(state: &mut S) -> &mut Vec<Self> {
        state.application_deployments_mut()
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::site::store::v1::SiteCurrentState;

    use super::*;

    #[test]
    fn a_first_record_gets_revision_one_and_records_stay_sorted() {
        let mut state = SiteCurrentState::default();

        let second = upsert_record(&mut state, model("b"), None).expect("insert b");
        let first = upsert_record(&mut state, model("a"), None).expect("insert a");

        assert_eq!(
            [second, first],
            [mutation(1, 1), mutation(2, 1)],
            "each write advances the storage revision"
        );
        assert_eq!(model_records(&state), [("a", 1), ("b", 1)]);
    }

    #[test]
    fn a_replacement_naming_the_stored_revision_advances_it() {
        let mut state = SiteCurrentState::default();
        upsert_record(&mut state, model("a"), None).expect("insert");

        let replaced = upsert_record(&mut state, model("a"), Some(1)).expect("replace");

        assert_eq!(replaced, mutation(2, 2));
        assert_eq!(model_records(&state), [("a", 2)]);
    }

    #[test]
    fn a_write_from_a_stale_or_wrong_expectation_is_refused_and_changes_nothing() {
        let mut state = SiteCurrentState::default();
        upsert_record(&mut state, model("a"), None).expect("insert");
        let before = state.clone();

        let exists = upsert_record(&mut state, model("a"), None);
        let missing = upsert_record(&mut state, model("b"), Some(1));
        let stale = upsert_record(&mut state, model("a"), Some(7));
        let remove_missing = remove_record::<_, CurrentModelDeployment>(&mut state, "b", 1);
        let remove_stale = remove_record::<_, CurrentModelDeployment>(&mut state, "a", 7);

        assert!(matches!(exists, Err(StoreError::AlreadyExists)));
        assert!(matches!(missing, Err(StoreError::NotFound)));
        assert!(matches!(stale, Err(StoreError::RevisionConflict)));
        assert!(matches!(remove_missing, Err(StoreError::NotFound)));
        assert!(matches!(remove_stale, Err(StoreError::RevisionConflict)));
        assert_eq!(state, before);
    }

    #[test]
    fn a_removal_naming_the_stored_revision_removes_only_that_record() {
        let mut state = SiteCurrentState::default();
        upsert_record(&mut state, model("a"), None).expect("insert a");
        upsert_record(&mut state, model("b"), None).expect("insert b");

        let removed =
            remove_record::<_, CurrentModelDeployment>(&mut state, "a", 1).expect("remove");

        assert_eq!(removed, mutation(3, 1));
        assert_eq!(model_records(&state), [("b", 1)]);
    }

    #[test]
    fn each_owner_writes_only_its_own_section() {
        let mut state = SiteCurrentState::default();
        upsert_record(&mut state, model("a"), None).expect("model");

        let application = upsert_record(
            &mut state,
            CurrentApplicationDeployment {
                application_deployment_id: "a".to_owned(),
                ..Default::default()
            },
            None,
        )
        .expect("application");

        assert_eq!(application, mutation(2, 1));
        assert_eq!(model_records(&state), [("a", 1)]);
        assert_eq!(state.application_deployments.len(), 1);
    }

    #[test]
    fn an_exhausted_storage_revision_refuses_the_write() {
        let mut state = SiteCurrentState {
            storage_revision: u64::MAX,
            ..Default::default()
        };

        let exhausted = upsert_record(&mut state, model("a"), None);

        assert!(matches!(exhausted, Err(StoreError::RevisionExhausted)));
    }

    fn model(id: &str) -> CurrentModelDeployment {
        CurrentModelDeployment {
            model_deployment_id: id.to_owned(),
            ..Default::default()
        }
    }

    fn model_records(state: &SiteCurrentState) -> Vec<(&str, u64)> {
        state
            .model_deployments
            .iter()
            .map(|record| (record.model_deployment_id.as_str(), record.record_revision))
            .collect()
    }

    fn mutation(storage_revision: u64, record_revision: u64) -> RecordMutation {
        RecordMutation {
            storage_revision,
            record_revision,
        }
    }
}
