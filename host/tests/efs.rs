// SPDX-License-Identifier: GPL-3.0-only
//! The easy-fs host test: one filesystem, one file-backed device.

use easy_fs::{
    BLOCK_SZ, EasyFileSystem, Inode, S_IFCHR, S_IFDIR, S_IFMT, S_IFREG, VfsError,
    block_cache_sync_all, makedev,
};
use easy_fs_host::BlockFile;
use std::sync::Arc;

/// Iterate a directory into `(name, inode_id, is_dir)` triples.
fn dirents(inode: &Inode) -> Vec<(String, u32, bool)> {
    let mut entries = Vec::new();
    let mut offset = 0;
    while let Some(dirent) = inode.dirent_at(offset) {
        offset = dirent.next_offset;
        entries.push((dirent.name, dirent.inode_id, dirent.is_dir));
    }
    entries
}

/// Read `inode` from offset zero to its end.
fn read_all(inode: &Inode) -> Vec<u8> {
    let mut data = vec![0u8; inode.size() as usize];
    assert_eq!(inode.read_at(0, &mut data), data.len());
    data
}

/// One expected `dirents` triple.
fn entry(name: &str, inode_id: u32, is_dir: bool) -> (String, u32, bool) {
    (name.to_string(), inode_id, is_dir)
}

/// The error of a failed operation whose success value has no `Debug`.
fn err<T>(result: Result<T, VfsError>) -> VfsError {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(error) => error,
    }
}

/// A deterministic digit stream: xorshift64, advanced once per digit.
fn next_digit(state: &mut u64) -> char {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    char::from(b'0' + (*state % 10) as u8)
}

// One test only: the block cache is a process-wide singleton, so two tests
// running in parallel would race over it.
#[test]
fn efs_test() -> std::io::Result<()> {
    // The working directory is host/; its target/ is not the cargo one.
    std::fs::create_dir_all("target")?;
    let block_file = Arc::new(BlockFile::create("target/fs.img", 4096)?);
    EasyFileSystem::create(block_file.clone(), 4096, 1);
    let efs = EasyFileSystem::open(block_file.clone());
    let root_inode = Arc::new(EasyFileSystem::root_inode(&efs));

    // The device counts as (reads, writes) of this BlockFile. The counters start
    // at creation, so a pair taken before and after an operation is its delta.
    let counts = || (block_file.reads(), block_file.writes());

    // The root is a directory owned by root, mode 0o755.
    assert_eq!(root_inode.mode(), S_IFDIR | 0o755);
    assert_eq!(root_inode.uid(), 0);
    assert_eq!(root_inode.gid(), 0);

    // "." and ".." are real entries naming the root itself.
    assert_eq!(root_inode.nlink(), 2);
    assert_eq!(
        dirents(&root_inode),
        vec![entry(".", 0, true), entry("..", 0, true)]
    );
    assert_eq!(root_inode.find(".").unwrap().inode_id(), 0);
    assert_eq!(root_inode.find("..").unwrap().inode_id(), 0);

    // A regular file starts with one link; names are validated.
    let greet = "Hello, world!";
    let filea = root_inode.create_file("filea", 0o644, 0, 0).unwrap();
    assert!(filea.is_file());
    assert_eq!(filea.nlink(), 1);
    assert_eq!(
        err(root_inode.create_file("filea", 0o644, 0, 0)),
        VfsError::Exists
    );
    assert_eq!(
        err(root_inode.create_file("", 0o644, 0, 0)),
        VfsError::InvalidName
    );
    assert_eq!(
        err(root_inode.create_file(&"x".repeat(28), 0o644, 0, 0)),
        VfsError::InvalidName
    );
    assert_eq!(
        err(filea.create_file("child", 0o644, 0, 0)),
        VfsError::NotDirectory
    );

    // Data round-trips and truncate frees it.
    filea.write_at(0, greet.as_bytes());
    assert_eq!(filea.size(), greet.len() as u32);
    let mut buf = [0u8; 32];
    assert_eq!(filea.read_at(0, &mut buf), greet.len());
    assert_eq!(core::str::from_utf8(&buf[..greet.len()]).unwrap(), greet);
    filea.truncate();
    assert_eq!(filea.size(), 0);
    assert_eq!(filea.read_at(0, &mut buf), 0);
    filea.write_at(0, greet.as_bytes());
    assert_eq!(filea.read_at(0, &mut buf), greet.len());
    assert_eq!(filea.read_at(1024, &mut buf), 0);

    // A new directory names itself and its parent and bumps the parent's nlink.
    let d1 = root_inode.create_dir("d1", 0o755, 0, 0).unwrap();
    assert!(d1.is_dir());
    assert_eq!(d1.nlink(), 2);
    assert_eq!(root_inode.nlink(), 3);
    assert_eq!(
        dirents(&d1),
        vec![entry(".", d1.inode_id(), true), entry("..", 0, true)]
    );
    assert_eq!(
        err(root_inode.create_dir("d1", 0o755, 0, 0)),
        VfsError::Exists
    );

    // Hard links share the inode and its data.
    root_inode.link("filea2", &filea).unwrap();
    assert_eq!(filea.nlink(), 2);
    let filea2 = root_inode.find("filea2").unwrap();
    assert_eq!(filea2.inode_id(), filea.inode_id());
    assert_eq!(filea2.read_at(0, &mut buf), greet.len());
    assert_eq!(
        root_inode.link("filea2", &filea).unwrap_err(),
        VfsError::Exists
    );
    assert_eq!(
        root_inode.link("d1link", &d1).unwrap_err(),
        VfsError::IsDirectory
    );
    root_inode.remove("filea2").unwrap();
    assert_eq!(filea.nlink(), 1);
    assert!(root_inode.find("filea2").is_none());
    assert_eq!(root_inode.remove("filea2").unwrap_err(), VfsError::NotFound);
    assert_eq!(root_inode.remove(".").unwrap_err(), VfsError::InvalidName);

    // Rename within a directory, replacing an existing regular file.
    root_inode
        .rename("filea", &root_inode, "filea_renamed")
        .unwrap();
    assert!(root_inode.find("filea").is_none());
    let filea_renamed = root_inode.find("filea_renamed").unwrap();
    assert_eq!(filea_renamed.inode_id(), filea.inode_id());
    root_inode
        .create_file("fileb", 0o644, 0, 0)
        .unwrap()
        .write_at(0, b"old");
    root_inode
        .rename("filea_renamed", &root_inode, "fileb")
        .unwrap();
    let fileb = root_inode.find("fileb").unwrap();
    assert_eq!(fileb.inode_id(), filea.inode_id());
    assert_eq!(fileb.read_at(0, &mut buf), greet.len());

    // Rename across directories: the data follows the inode.
    let d2 = root_inode.create_dir("d2", 0o755, 0, 0).unwrap();
    assert_eq!(root_inode.nlink(), 4);
    let moved = root_inode.create_file("moved", 0o644, 0, 0).unwrap();
    moved.write_at(0, b"data");
    root_inode.rename("moved", &d2, "moved2").unwrap();
    assert!(root_inode.find("moved").is_none());
    let moved2 = d2.find("moved2").unwrap();
    assert_eq!(moved2.inode_id(), moved.inode_id());
    assert_eq!(moved2.read_at(0, &mut buf), 4);

    // Moving a directory rewrites its ".." entry and both parents' nlink.
    root_inode.rename("d1", &d2, "d1_moved").unwrap();
    assert_eq!(root_inode.nlink(), 3);
    assert_eq!(d2.nlink(), 3);
    assert_eq!(d1.find("..").unwrap().inode_id(), d2.inode_id());
    assert_eq!(d2.find("d1_moved").unwrap().inode_id(), d1.inode_id());

    // A directory cannot be moved into its own subtree.
    assert_eq!(
        d2.rename("d1_moved", &d1, "inside").unwrap_err(),
        VfsError::InvalidName
    );
    assert_eq!(
        root_inode.rename("d2", &d1, "d2_in_d1").unwrap_err(),
        VfsError::InvalidName
    );

    // rmdir refuses a non-empty directory and frees directories bottom-up.
    assert_eq!(root_inode.remove("d2").unwrap_err(), VfsError::NotEmpty);
    d2.remove("moved2").unwrap();
    d2.remove("d1_moved").unwrap();
    assert_eq!(d2.nlink(), 2);
    root_inode.remove("d2").unwrap();
    assert_eq!(root_inode.nlink(), 2);
    assert!(root_inode.find("d2").is_none());

    // A directory spanning several data blocks iterates and shrinks correctly.
    let many = root_inode.create_dir("many", 0o755, 0, 0).unwrap();
    const MANY: usize = 40;
    for i in 0..MANY {
        many.create_file(&format!("f{}", i), 0o644, 0, 0).unwrap();
    }
    let entries = dirents(&many);
    assert_eq!(entries.len(), MANY + 2);
    assert_eq!(entries[0], entry(".", many.inode_id(), true));
    assert_eq!(entries[1], entry("..", 0, true));
    assert_eq!(
        entries[2],
        entry("f0", many.find("f0").unwrap().inode_id(), false)
    );
    assert_eq!(entries[MANY + 1].0, format!("f{}", MANY - 1));
    for i in 0..MANY {
        many.remove(&format!("f{}", i)).unwrap();
    }
    assert_eq!(
        dirents(&many),
        vec![entry(".", many.inode_id(), true), entry("..", 0, true)]
    );
    root_inode.remove("many").unwrap();
    assert_eq!(root_inode.nlink(), 2);

    // Big files cross the direct, indirect1 and indirect2 boundaries.
    let big = fileb.clone();
    let random_str_test = |len: usize| {
        big.truncate();
        assert_eq!(big.size(), 0);
        let mut state = 0x2545_f491_4f6c_dd1d;
        let mut data = String::new();
        for _ in 0..len {
            data.push(next_digit(&mut state));
        }
        big.write_at(0, data.as_bytes());
        assert_eq!(big.size(), len as u32);
        let mut read_buffer = [0u8; 127];
        let mut offset = 0usize;
        let mut read_data = String::new();
        loop {
            let n = big.read_at(offset, &mut read_buffer);
            if n == 0 {
                break;
            }
            offset += n;
            read_data.push_str(core::str::from_utf8(&read_buffer[..n]).unwrap());
        }
        assert_eq!(data, read_data);
    };
    random_str_test(4 * BLOCK_SZ);
    random_str_test(8 * BLOCK_SZ + BLOCK_SZ / 2);
    random_str_test(26 * BLOCK_SZ);
    random_str_test(27 * BLOCK_SZ);
    random_str_test(27 * BLOCK_SZ + 1);
    random_str_test(100 * BLOCK_SZ);
    random_str_test(154 * BLOCK_SZ);
    random_str_test(155 * BLOCK_SZ);
    random_str_test(155 * BLOCK_SZ + 1);
    random_str_test(400 * BLOCK_SZ);
    random_str_test(1000 * BLOCK_SZ);
    random_str_test(2000 * BLOCK_SZ);

    assert_eq!(root_inode.nlink(), 2);

    // Metadata round-trips: mode, owner and device number of every inode kind.
    let owned = root_inode.create_file("owned", 0o640, 7, 8).unwrap();
    assert_eq!(owned.mode(), S_IFREG | 0o640);
    assert_eq!((owned.uid(), owned.gid()), (7, 8));
    assert_eq!(owned.dev(), 0);
    let meta = root_inode.create_dir("meta", 0o750, 9, 10).unwrap();
    assert_eq!(meta.mode(), S_IFDIR | 0o750);
    assert_eq!((meta.uid(), meta.gid()), (9, 10));
    let null = root_inode
        .create_node("null", S_IFCHR | 0o666, 11, 12, makedev(1, 3))
        .unwrap();
    assert_eq!(null.mode(), S_IFCHR | 0o666);
    assert_eq!((null.uid(), null.gid()), (11, 12));
    assert_eq!(null.dev(), makedev(1, 3));
    assert_eq!(null.nlink(), 1);
    assert_eq!(null.size(), 0);
    assert!(!null.is_file());
    assert!(!null.is_dir());
    // set_mode keeps the type and set_owner rewrites the owner.
    owned.set_mode((owned.mode() & S_IFMT) | 0o600);
    owned.set_owner(1, 2);
    // A regular file's direct[0] is a data block, never read as a device number.
    owned.write_at(0, b"data");
    assert_eq!(owned.dev(), 0);
    owned.truncate();
    assert_eq!(owned.dev(), 0);

    // Reopen the image: the metadata above survives.
    block_cache_sync_all();
    let efs = EasyFileSystem::open(block_file.clone());
    let root_inode = Arc::new(EasyFileSystem::root_inode(&efs));
    assert_eq!(root_inode.mode(), S_IFDIR | 0o755);
    let owned = root_inode.find("owned").unwrap();
    assert_eq!(owned.mode(), S_IFREG | 0o600);
    assert_eq!((owned.uid(), owned.gid()), (1, 2));
    assert_eq!(owned.dev(), 0);
    let meta = root_inode.find("meta").unwrap();
    assert_eq!(meta.mode(), S_IFDIR | 0o750);
    assert_eq!((meta.uid(), meta.gid()), (9, 10));
    let null = root_inode.find("null").unwrap();
    assert_eq!(null.mode(), S_IFCHR | 0o666);
    assert_eq!((null.uid(), null.gid()), (11, 12));
    assert_eq!(null.dev(), makedev(1, 3));
    assert_eq!(null.nlink(), 1);
    assert_eq!(null.size(), 0);

    // M2.4 delayed write: a mutation waits in the cache for a flush, and a dirty
    // block is read back from the cache. The file is created before the baseline
    // so that no unrelated eviction can move the device write count.
    let delayed = root_inode.create_file("delayed", 0o644, 0, 0).unwrap();
    let payload = vec![0x5a; 4 * BLOCK_SZ];
    delayed.write_at(0, &payload);
    block_cache_sync_all();
    let (reads_before, writes_before) = counts();
    let payload2 = vec![0xa5; 4 * BLOCK_SZ];
    delayed.write_at(0, &payload2);
    assert_eq!(
        counts(),
        (reads_before, writes_before),
        "a write waits for a flush"
    );
    assert_eq!(&read_all(&delayed), &payload2);
    assert_eq!(
        counts(),
        (reads_before, writes_before),
        "a dirty block reads from the cache"
    );
    block_cache_sync_all();
    let (_, writes_after_sync) = counts();
    assert!(
        writes_after_sync >= writes_before + 4,
        "the flush writes the four data blocks"
    );

    // M2.4 capacity: 150 blocks across five files, more than the cache holds,
    // flushed and read back. 30 blocks per file cross the direct/indirect1
    // boundary at 26.
    const FILE_BLOCKS: usize = 30;
    let mut contents: Vec<Vec<u8>> = Vec::new();
    for i in 0..5 {
        let data = vec![b'a' + i as u8; FILE_BLOCKS * BLOCK_SZ];
        let file = root_inode
            .create_file(&format!("cap{}", i), 0o644, 0, 0)
            .unwrap();
        assert_eq!(file.write_at(0, &data), data.len());
        contents.push(data);
    }
    let hot_data = vec![0x77u8; 3 * BLOCK_SZ];
    root_inode
        .create_file("hot", 0o644, 0, 0)
        .unwrap()
        .write_at(0, &hot_data);
    block_cache_sync_all();
    // "hot" is read first, so the 150 blocks after it evict it again
    assert_eq!(&read_all(&root_inode.find("hot").unwrap()), &hot_data);
    for (i, data) in contents.iter().enumerate() {
        let file = root_inode.find(&format!("cap{}", i)).unwrap();
        assert_eq!(file.size(), data.len() as u32);
        assert_eq!(&read_all(&file), data);
    }

    // M2.4 hash hits: the evicted file is reloaded once, then served from its bucket
    let hot = root_inode.find("hot").unwrap();
    let (reads_before, _) = counts();
    assert_eq!(&read_all(&hot), &hot_data);
    let (reads_miss, _) = counts();
    assert!(
        reads_miss > reads_before,
        "the evicted file comes back from the device"
    );
    assert_eq!(&read_all(&hot), &hot_data);
    assert_eq!(counts().0, reads_miss, "a hit touches no device");

    // M2.4 reclamation: a shrinking directory returns its data blocks
    let free_before = efs.lock().free_data_blocks();
    let reclaim = root_inode.create_dir("reclaim", 0o755, 0, 0).unwrap();
    for i in 0..50 {
        reclaim
            .create_file(&format!("f{}", i), 0o644, 0, 0)
            .unwrap();
    }
    // 52 entries span four data blocks; the files themselves hold no data
    let free_full = efs.lock().free_data_blocks();
    assert_eq!(free_full, free_before - 4);
    for i in 0..50 {
        reclaim.remove(&format!("f{}", i)).unwrap();
    }
    // back to the single block of "." and "..", the other three are returned
    let free_shrunk = efs.lock().free_data_blocks();
    assert_eq!(free_shrunk, free_before - 1);
    drop(reclaim);
    root_inode.remove("reclaim").unwrap();
    let free_end = efs.lock().free_data_blocks();
    assert_eq!(free_end, free_before);
    println!("free data blocks: {free_before} -> {free_full} -> {free_shrunk} -> {free_end}");

    // M2.4 reclamation past the indirect1 boundary: 2502 entries span 157 data
    // blocks, 160 with the indirect1 block, the indirect2 block and its one table.
    // 40 removals shrink the directory back under the 154 blocks of indirect1 and
    // free three data blocks, their table and both indirect blocks.
    let free_before_deep = efs.lock().free_data_blocks();
    let deep = root_inode.create_dir("deep", 0o755, 0, 0).unwrap();
    for i in 0..2500 {
        deep.create_file(&format!("f{}", i), 0o644, 0, 0).unwrap();
    }
    let free_deep = efs.lock().free_data_blocks();
    assert_eq!(free_deep, free_before_deep - 160);
    for i in 0..40 {
        deep.remove(&format!("f{}", i)).unwrap();
    }
    let free_deep_shrunk = efs.lock().free_data_blocks();
    assert_eq!(free_deep_shrunk, free_deep + 5);
    println!("free data blocks: {free_deep} -> {free_deep_shrunk}");

    // Within-bucket LRU: a re-read block moves to the back of its bucket so a
    // subsequent miss evicts an older block instead.
    let lru_hot = root_inode.create_file("lru_hot", 0o644, 0, 0).unwrap();
    let lru_hot_data = vec![0x3cu8; BLOCK_SZ];
    assert_eq!(lru_hot.write_at(0, &lru_hot_data), BLOCK_SZ);
    let lru_fill = root_inode.create_file("lru_fill", 0o644, 0, 0).unwrap();
    let lru_fill_data = vec![0x99u8; 128 * BLOCK_SZ];
    assert_eq!(lru_fill.write_at(0, &lru_fill_data), lru_fill_data.len());
    block_cache_sync_all();
    let mut chunk = vec![0u8; 64 * BLOCK_SZ];
    // Fill all 64 caches with the first 64 blocks of lru_fill, then load lru_hot.
    assert_eq!(lru_fill.read_at(0, &mut chunk), 64 * BLOCK_SZ);
    assert_eq!(&read_all(&lru_hot), &lru_hot_data);
    // Load 48 fresh blocks (3 per bucket) so lru_hot reaches the front of its bucket.
    assert_eq!(
        lru_fill.read_at(64 * BLOCK_SZ, &mut chunk[..48 * BLOCK_SZ]),
        48 * BLOCK_SZ
    );
    // Touch lru_hot so LRU moves it to the back of its bucket.
    assert_eq!(&read_all(&lru_hot), &lru_hot_data);
    // Load 16 more fresh blocks (1 per bucket), evicting each bucket's front.
    assert_eq!(
        lru_fill.read_at(112 * BLOCK_SZ, &mut chunk[..16 * BLOCK_SZ]),
        16 * BLOCK_SZ
    );
    let (reads_before, _) = counts();
    assert_eq!(&read_all(&lru_hot), &lru_hot_data);
    assert_eq!(
        counts().0,
        reads_before,
        "a recently read block stays resident under LRU"
    );

    // Orphan inode: unlinking or overwriting an open file defers freeing its
    // inode and data blocks until the last live Inode is dropped.
    let free_before_orphan = efs.lock().free_data_blocks();
    let orphan = root_inode.create_file("orphan", 0o644, 0, 0).unwrap();
    let orphan_data = vec![0x6du8; 2 * BLOCK_SZ];
    assert_eq!(orphan.write_at(0, &orphan_data), orphan_data.len());
    root_inode.remove("orphan").unwrap();
    assert!(root_inode.find("orphan").is_none());
    assert_eq!(orphan.nlink(), 0);
    assert_eq!(&read_all(&orphan), &orphan_data);
    assert_eq!(orphan.write_at(0, b"still-open"), 10);
    let mut head = [0u8; 10];
    assert_eq!(orphan.read_at(0, &mut head), 10);
    assert_eq!(&head, b"still-open");
    assert_eq!(efs.lock().free_data_blocks(), free_before_orphan - 2);
    drop(orphan);
    assert_eq!(efs.lock().free_data_blocks(), free_before_orphan);

    // Overwriting an open target via rename also defers freeing until drop.
    let old_target = root_inode.create_file("ren_dst", 0o644, 0, 0).unwrap();
    assert_eq!(old_target.write_at(0, b"old-data"), 8);
    let src = root_inode.create_file("ren_src", 0o644, 0, 0).unwrap();
    assert_eq!(src.write_at(0, b"new-data"), 8);
    drop(src);
    root_inode
        .rename("ren_src", &root_inode, "ren_dst")
        .unwrap();
    assert_eq!(old_target.nlink(), 0);
    assert_eq!(&read_all(&old_target), b"old-data");
    drop(old_target);
    root_inode.remove("ren_dst").unwrap();
    assert_eq!(efs.lock().free_data_blocks(), free_before_orphan);

    Ok(())
}
