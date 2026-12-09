//! `redb` value encoding backed by `postcard`.
//!
//! Provides [`StoredValue`] and [`PostcardValue`]
//! so typed Rust structs can be stored directly in compile-time checked `redb::TableDefinition` tables
//! without raw byte boilerplate.

use std::fmt::Debug;
use std::marker::PhantomData;

use redb::{TypeName, Value};
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Stable on-disk type identifier for values serialized with [`PostcardValue`].
///
/// Using an explicit constant instead of `std::any::type_name` ensures
/// that moving a struct between modules never breaks compatibility with existing `.redb` database files.
pub trait StoredValue: Debug + Serialize + DeserializeOwned + 'static {
    /// Globally unique, stable type name recorded in `redb` table metadata.
    const TYPE_NAME: &'static str;
}

/// `redb::Value` adapter that encodes and decodes `T` with `postcard`.
#[derive(Debug)]
pub struct PostcardValue<T>(PhantomData<T>);

impl<T> Value for PostcardValue<T>
where
    T: StoredValue,
{
    type SelfType<'a>
        = T
    where
        Self: 'a;

    type AsBytes<'a>
        = Vec<u8>
    where
        Self: 'a;

    fn fixed_width() -> Option<usize> {
        None
    }

    fn from_bytes<'a>(data: &'a [u8]) -> Self::SelfType<'a>
    where
        Self: 'a,
    {
        postcard::from_bytes(data).expect("redb PostcardValue bytes should deserialize into their registered type")
    }

    fn as_bytes<'a, 'b: 'a>(value: &'a Self::SelfType<'b>) -> Self::AsBytes<'a>
    where
        Self: 'b,
    {
        postcard::to_allocvec(value).expect("redb PostcardValue should serialize with postcard")
    }

    fn type_name() -> TypeName {
        TypeName::new(T::TYPE_NAME)
    }
}

#[cfg(test)]
mod test_postcard_value {
    use redb::{ReadableDatabase, ReadableTable, TableDefinition};
    use serde::Deserialize;

    use super::*;
    use crate::store;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct SampleRecord {
        name: String,
        count: u64,
        flag: bool,
    }

    impl StoredValue for SampleRecord {
        const TYPE_NAME: &'static str = "cli_tools_db::test::SampleRecord";
    }

    const SAMPLE_TABLE: TableDefinition<&str, PostcardValue<SampleRecord>> = TableDefinition::new("sample_records");

    #[test]
    fn round_trips_typed_struct_through_redb_table() {
        let database = store::open_in_memory().unwrap();
        let record = SampleRecord {
            name: "alpha".to_string(),
            count: 42,
            flag: true,
        };

        let write_txn = database.begin_write().unwrap();
        {
            let mut table = write_txn.open_table(SAMPLE_TABLE).unwrap();
            table.insert("key-1", &record).unwrap();
        }
        write_txn.commit().unwrap();

        let read_txn = database.begin_read().unwrap();
        let table = read_txn.open_table(SAMPLE_TABLE).unwrap();
        let loaded = table.get("key-1").unwrap().unwrap().value();
        assert_eq!(loaded, record);
    }

    #[test]
    fn exposes_stable_type_name_and_variable_width() {
        assert_eq!(PostcardValue::<SampleRecord>::fixed_width(), None);
        assert_eq!(
            PostcardValue::<SampleRecord>::type_name(),
            TypeName::new("cli_tools_db::test::SampleRecord")
        );
    }
}
