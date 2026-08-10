use std::{
    collections::BTreeMap,
    ffi::{CStr, CString},
    fs, iter,
    marker::PhantomData,
    path::Path,
    ptr,
};

use libc::{c_char, c_int, size_t};

use crate::{
    cloud::{BranchInfo, CloudBucketOptions, CloudFileSystem, CreateBranchOptions, ForkPoint},
    column_family::ColumnFamilyTtl,
    db::{DBCommon, DBInner},
    ffi,
    ffi_util::to_cpath,
    write_batch::WriteBatchWithTransaction,
    AsColumnFamilyRef, ColumnFamilyDescriptor, Error, OptimisticTransactionOptions, Options,
    ThreadMode, Transaction, WriteOptions, DEFAULT_COLUMN_FAMILY_NAME,
};

/// A type alias to RocksDB Cloud Optimistic Transaction DB.
///
/// See [`DBCommon`] for the full list of methods.
#[cfg(not(feature = "multi-threaded-cf"))]
pub type CloudOptimisticTransactionDB<T = crate::SingleThreaded> =
    DBCommon<T, CloudOptimisticTransactionDBInner>;
#[cfg(feature = "multi-threaded-cf")]
pub type CloudOptimisticTransactionDB<T = crate::MultiThreaded> =
    DBCommon<T, CloudOptimisticTransactionDBInner>;

pub struct CloudOptimisticTransactionDBInner {
    base: *mut ffi::rocksdb_t,
    db: *mut ffi::rocksdb_cloud_otxn_db_t,
    _cloud_fs: CloudFileSystem,
}

impl DBInner for CloudOptimisticTransactionDBInner {
    fn inner(&self) -> *mut ffi::rocksdb_t {
        self.base
    }
}

impl Drop for CloudOptimisticTransactionDBInner {
    fn drop(&mut self) {
        unsafe {
            ffi::rocksdb_optimistictransactiondb_close_base_db(self.base);
            ffi::rocksdb_cloud_otxn_db_close(self.db);
        }
    }
}

// Note: flush() is provided by DBCommon via the DBInner trait.

impl<T: ThreadMode> CloudOptimisticTransactionDB<T> {
    /// Opens a cloud optimistic transaction database.
    pub fn open<P: AsRef<Path>>(
        opts: &Options,
        cloud_fs: &CloudFileSystem,
        path: P,
    ) -> Result<Self, Error> {
        Self::open_cf(opts, cloud_fs, path, None::<&str>)
    }

    /// Opens with column family names.
    pub fn open_cf<P, I, N>(
        opts: &Options,
        cloud_fs: &CloudFileSystem,
        path: P,
        cfs: I,
    ) -> Result<Self, Error>
    where
        P: AsRef<Path>,
        I: IntoIterator<Item = N>,
        N: AsRef<str>,
    {
        let cfs = cfs
            .into_iter()
            .map(|name| ColumnFamilyDescriptor::new(name.as_ref(), Options::default()));
        Self::open_cf_descriptors_internal(opts, cloud_fs, path, cfs)
    }

    /// Opens with column family descriptors.
    pub fn open_cf_descriptors<P, I>(
        opts: &Options,
        cloud_fs: &CloudFileSystem,
        path: P,
        cfs: I,
    ) -> Result<Self, Error>
    where
        P: AsRef<Path>,
        I: IntoIterator<Item = ColumnFamilyDescriptor>,
    {
        Self::open_cf_descriptors_internal(opts, cloud_fs, path, cfs)
    }

    fn open_cf_descriptors_internal<P, I>(
        opts: &Options,
        cloud_fs: &CloudFileSystem,
        path: P,
        cfs: I,
    ) -> Result<Self, Error>
    where
        P: AsRef<Path>,
        I: IntoIterator<Item = ColumnFamilyDescriptor>,
    {
        let cfs: Vec<_> = cfs.into_iter().collect();
        let outlive = iter::once(opts.outlive.clone())
            .chain(cfs.iter().map(|cf| cf.options.outlive.clone()))
            .collect();

        let cpath = to_cpath(&path)?;
        if let Err(e) = fs::create_dir_all(&path) {
            return Err(Error::new(format!(
                "Failed to create RocksDB directory: `{e:?}`."
            )));
        }

        let cache_path = cloud_fs.persistent_cache_path_c();
        let cache_size = cloud_fs.persistent_cache_size_gb();

        let db: *mut ffi::rocksdb_cloud_otxn_db_t;
        let mut cf_map = BTreeMap::new();

        if cfs.is_empty() {
            db = unsafe {
                ffi_try!(ffi::rocksdb_cloud_otxn_db_open(
                    opts.inner,
                    cpath.as_ptr(),
                    cache_path.as_ptr(),
                    cache_size,
                ))
            };
        } else {
            let mut cfs_v = cfs;
            if !cfs_v.iter().any(|cf| cf.name == DEFAULT_COLUMN_FAMILY_NAME) {
                cfs_v.push(ColumnFamilyDescriptor {
                    name: String::from(DEFAULT_COLUMN_FAMILY_NAME),
                    options: Options::default(),
                    ttl: ColumnFamilyTtl::SameAsDb,
                });
            }

            let c_cfs: Vec<CString> = cfs_v
                .iter()
                .map(|cf| CString::new(cf.name.as_bytes()).unwrap())
                .collect();
            let cfnames: Vec<_> = c_cfs.iter().map(|cf| cf.as_ptr()).collect();
            let mut cfhandles: Vec<_> = cfs_v.iter().map(|_| ptr::null_mut()).collect();
            let cfopts: Vec<_> = cfs_v
                .iter()
                .map(|cf| cf.options.inner.cast_const())
                .collect();

            db = unsafe {
                ffi_try!(ffi::rocksdb_cloud_otxn_db_open_column_families(
                    opts.inner,
                    cpath.as_ptr(),
                    cache_path.as_ptr(),
                    cache_size,
                    cfs_v.len() as c_int,
                    cfnames.as_ptr(),
                    cfopts.as_ptr(),
                    cfhandles.as_mut_ptr(),
                ))
            };

            for handle in &cfhandles {
                if handle.is_null() {
                    return Err(Error::new(
                        "Received null column family handle from DB.".to_owned(),
                    ));
                }
            }

            for (cf_desc, inner) in cfs_v.iter().zip(cfhandles) {
                cf_map.insert(cf_desc.name.clone(), inner);
            }
        }

        if db.is_null() {
            return Err(Error::new("Could not initialize database.".to_owned()));
        }

        let otxn_db = unsafe { ffi::rocksdb_cloud_otxn_db_get_txn_db(db) };
        if otxn_db.is_null() {
            unsafe { ffi::rocksdb_cloud_otxn_db_close(db) };
            return Err(Error::new("Could not initialize database.".to_owned()));
        }

        let base = unsafe { ffi::rocksdb_optimistictransactiondb_get_base_db(otxn_db) };
        if base.is_null() {
            unsafe { ffi::rocksdb_cloud_otxn_db_close(db) };
            return Err(Error::new("Could not initialize database.".to_owned()));
        }

        let inner = CloudOptimisticTransactionDBInner {
            base,
            db,
            _cloud_fs: cloud_fs.clone(),
        };

        Ok(Self::new(
            inner,
            T::new_cf_map_internal(cf_map),
            path.as_ref().to_path_buf(),
            outlive,
        ))
    }

    /// Capture a fork point: the current epoch, next file number, and
    /// CLOUDMANIFEST cookie. This is a metadata-only operation.
    pub fn capture_fork_point(&self) -> Result<ForkPoint, Error> {
        unsafe {
            let mut epoch_ptr: *mut c_char = std::ptr::null_mut();
            let mut file_number: u64 = 0;
            let mut cookie_ptr: *mut c_char = std::ptr::null_mut();

            ffi_try!(ffi::rocksdb_cloud_otxn_db_capture_fork_point(
                self.inner.db,
                &mut epoch_ptr,
                &mut file_number,
                &mut cookie_ptr,
            ));

            let epoch = if epoch_ptr.is_null() {
                String::new()
            } else {
                let s = CStr::from_ptr(epoch_ptr).to_string_lossy().into_owned();
                libc::free(epoch_ptr as *mut libc::c_void);
                s
            };
            let cookie = if cookie_ptr.is_null() {
                String::new()
            } else {
                let s = CStr::from_ptr(cookie_ptr).to_string_lossy().into_owned();
                libc::free(cookie_ptr as *mut libc::c_void);
                s
            };

            Ok(ForkPoint {
                epoch,
                file_number,
                cloud_manifest_cookie: cookie,
            })
        }
    }

    /// Create a zero-copy branch of this database at the given destination.
    /// The branch shares the parent's SST files via fallback_buckets.
    pub fn create_branch(
        &self,
        destination: &CloudBucketOptions,
        options: &CreateBranchOptions,
    ) -> Result<BranchInfo, Error> {
        unsafe {
            let mut dbid_ptr: *mut c_char = std::ptr::null_mut();
            ffi_try!(ffi::rocksdb_cloud_otxn_db_create_branch(
                self.inner.db,
                destination.inner,
                options.flush_memtable as libc::c_uchar,
                options.include_wal as libc::c_uchar,
                &mut dbid_ptr,
            ));
            let dbid = CStr::from_ptr(dbid_ptr).to_string_lossy().into_owned();
            libc::free(dbid_ptr as *mut libc::c_void);
            Ok(BranchInfo {
                dbid,
                object_path: destination.get_object_path(),
            })
        }
    }

    /// Detach this database from its parent branch, copying all referenced
    /// parent SSTs into this database's own path.
    pub fn detach_branch(&self) -> Result<(), Error> {
        unsafe {
            ffi_try!(ffi::rocksdb_cloud_otxn_db_detach_branch(self.inner.db));
        }
        Ok(())
    }

    /// List all child branches of this database.
    pub fn list_branches(&self) -> Result<Vec<BranchInfo>, Error> {
        unsafe {
            let mut dbids_ptr: *mut *mut c_char = std::ptr::null_mut();
            let mut paths_ptr: *mut *mut c_char = std::ptr::null_mut();
            let mut count: size_t = 0;
            ffi_try!(ffi::rocksdb_cloud_otxn_db_list_branches(
                self.inner.db,
                &mut dbids_ptr,
                &mut paths_ptr,
                &mut count,
            ));
            if count > 0 && (dbids_ptr.is_null() || paths_ptr.is_null()) {
                return Err(Error::new("list_branches returned null arrays".to_string()));
            }
            let mut result = Vec::with_capacity(count);
            for i in 0..count {
                let dbid = CStr::from_ptr(*dbids_ptr.add(i))
                    .to_string_lossy()
                    .into_owned();
                let object_path = CStr::from_ptr(*paths_ptr.add(i))
                    .to_string_lossy()
                    .into_owned();
                result.push(BranchInfo { dbid, object_path });
            }
            ffi::rocksdb_cloud_db_free_branch_list(dbids_ptr, paths_ptr, count);
            Ok(result)
        }
    }

    /// Creates a transaction with default options.
    pub fn transaction(&self) -> Transaction<'_, Self> {
        self.transaction_opt(
            &WriteOptions::default(),
            &OptimisticTransactionOptions::default(),
        )
    }

    /// Creates a transaction with the given options.
    pub fn transaction_opt(
        &self,
        writeopts: &WriteOptions,
        otxn_opts: &OptimisticTransactionOptions,
    ) -> Transaction<'_, Self> {
        let otxn_db = unsafe { ffi::rocksdb_cloud_otxn_db_get_txn_db(self.inner.db) };
        Transaction {
            inner: unsafe {
                ffi::rocksdb_optimistictransaction_begin(
                    otxn_db,
                    writeopts.inner,
                    otxn_opts.inner,
                    ptr::null_mut(),
                )
            },
            _marker: PhantomData,
        }
    }

    pub fn write_opt(
        &self,
        batch: WriteBatchWithTransaction<true>,
        writeopts: &WriteOptions,
    ) -> Result<(), Error> {
        let otxn_db = unsafe { ffi::rocksdb_cloud_otxn_db_get_txn_db(self.inner.db) };
        unsafe {
            ffi_try!(ffi::rocksdb_optimistictransactiondb_write(
                otxn_db,
                writeopts.inner,
                batch.inner
            ));
        }
        Ok(())
    }

    pub fn write(&self, batch: WriteBatchWithTransaction<true>) -> Result<(), Error> {
        self.write_opt(batch, &WriteOptions::default())
    }

    pub fn write_without_wal(&self, batch: WriteBatchWithTransaction<true>) -> Result<(), Error> {
        let mut wo = WriteOptions::new();
        wo.disable_wal(true);
        self.write_opt(batch, &wo)
    }

    /// Removes the database entries in the range `["from", "to")` using given write options.
    pub fn delete_range_cf_opt<K: AsRef<[u8]>>(
        &self,
        cf: &impl AsColumnFamilyRef,
        from: K,
        to: K,
        writeopts: &WriteOptions,
    ) -> Result<(), Error> {
        let from = from.as_ref();
        let to = to.as_ref();

        unsafe {
            ffi_try!(ffi::rocksdb_delete_range_cf(
                self.inner.inner(),
                writeopts.inner,
                cf.inner(),
                from.as_ptr() as *const c_char,
                from.len() as size_t,
                to.as_ptr() as *const c_char,
                to.len() as size_t,
            ));
            Ok(())
        }
    }

    /// Removes the database entries in the range `["from", "to")` using default write options.
    pub fn delete_range_cf<K: AsRef<[u8]>>(
        &self,
        cf: &impl AsColumnFamilyRef,
        from: K,
        to: K,
    ) -> Result<(), Error> {
        self.delete_range_cf_opt(cf, from, to, &WriteOptions::default())
    }
}
