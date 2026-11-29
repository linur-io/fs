// SPDX-License-Identifier: GPL-3.0-only
use super::{
    Bitmap, BlockDevice, DIRENT_SZ, DirEntry, DiskInode, Inode, S_IFDIR, SuperBlock,
    get_block_cache,
};
use crate::BLOCK_SZ;
use crate::sync::SpinMutex;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
///An easy file system on block
pub struct EasyFileSystem {
    ///Real device
    pub block_device: Arc<dyn BlockDevice>,
    ///Inode bitmap
    pub inode_bitmap: Bitmap,
    ///Data bitmap
    pub data_bitmap: Bitmap,
    inode_area_start_block: u32,
    data_area_start_block: u32,
    data_area_blocks: u32,
    open_inodes: BTreeMap<u32, usize>,
}

type DataBlock = [u8; BLOCK_SZ];
/// An easy fs over a block device
impl EasyFileSystem {
    /// A data block of block size
    pub fn create(
        block_device: Arc<dyn BlockDevice>,
        total_blocks: u32,
        inode_bitmap_blocks: u32,
    ) -> Arc<SpinMutex<Self>> {
        // calculate block size of areas & create bitmaps
        let inode_bitmap = Bitmap::new(1, inode_bitmap_blocks as usize);
        let inode_num = inode_bitmap.maximum();
        let inode_area_blocks =
            (inode_num * core::mem::size_of::<DiskInode>()).div_ceil(BLOCK_SZ) as u32;
        let inode_total_blocks = inode_bitmap_blocks + inode_area_blocks;
        let data_total_blocks = total_blocks - 1 - inode_total_blocks;
        let data_bitmap_blocks = data_total_blocks.div_ceil(4097);
        let data_area_blocks = data_total_blocks - data_bitmap_blocks;
        let data_bitmap = Bitmap::new(
            (1 + inode_total_blocks) as usize,
            data_bitmap_blocks as usize,
        );
        let mut efs = Self {
            block_device: Arc::clone(&block_device),
            inode_bitmap,
            data_bitmap,
            inode_area_start_block: 1 + inode_bitmap_blocks,
            data_area_start_block: 1 + inode_total_blocks + data_bitmap_blocks,
            data_area_blocks,
            open_inodes: BTreeMap::new(),
        };
        // clear all blocks
        for i in 0..total_blocks {
            get_block_cache(i as usize, Arc::clone(&block_device))
                .lock()
                .modify(0, |data_block: &mut DataBlock| {
                    for byte in data_block.iter_mut() {
                        *byte = 0;
                    }
                });
        }
        // initialize SuperBlock
        get_block_cache(0, Arc::clone(&block_device)).lock().modify(
            0,
            |super_block: &mut SuperBlock| {
                super_block.initialize(
                    total_blocks,
                    inode_bitmap_blocks,
                    inode_area_blocks,
                    data_bitmap_blocks,
                    data_area_blocks,
                );
            },
        );
        // write back immediately
        // create an inode for the root node "/" and give it its "." and ".." entries
        assert_eq!(efs.alloc_inode(), 0);
        let (root_inode_block_id, root_inode_offset) = efs.get_disk_inode_pos(0);
        let root_data_block = efs.alloc_data();
        let dot = DirEntry::new(".", 0);
        let dotdot = DirEntry::new("..", 0);
        get_block_cache(root_inode_block_id as usize, Arc::clone(&block_device))
            .lock()
            .modify(root_inode_offset, |disk_inode: &mut DiskInode| {
                disk_inode.initialize(S_IFDIR | 0o755, 0, 0);
                disk_inode.size = (2 * DIRENT_SZ) as u32;
                disk_inode.direct[0] = root_data_block;
                disk_inode.write_at(0, dot.as_bytes(), &block_device);
                disk_inode.write_at(DIRENT_SZ, dotdot.as_bytes(), &block_device);
            });
        Arc::new(SpinMutex::new(efs))
    }
    /// Open a block device as a filesystem
    pub fn open(block_device: Arc<dyn BlockDevice>) -> Arc<SpinMutex<Self>> {
        // read SuperBlock
        get_block_cache(0, Arc::clone(&block_device))
            .lock()
            .read(0, |super_block: &SuperBlock| {
                assert!(super_block.is_valid(), "Error loading EFS!");
                let inode_total_blocks =
                    super_block.inode_bitmap_blocks + super_block.inode_area_blocks;
                let efs = Self {
                    block_device,
                    inode_bitmap: Bitmap::new(1, super_block.inode_bitmap_blocks as usize),
                    data_bitmap: Bitmap::new(
                        (1 + inode_total_blocks) as usize,
                        super_block.data_bitmap_blocks as usize,
                    ),
                    inode_area_start_block: 1 + super_block.inode_bitmap_blocks,
                    data_area_start_block: 1 + inode_total_blocks + super_block.data_bitmap_blocks,
                    data_area_blocks: super_block.data_area_blocks,
                    open_inodes: BTreeMap::new(),
                };
                Arc::new(SpinMutex::new(efs))
            })
    }
    /// Get the root inode of the filesystem
    pub fn root_inode(efs: &Arc<SpinMutex<Self>>) -> Inode {
        let (block_id, block_offset, block_device) = {
            let mut guard = efs.lock();
            guard.inc_open(0);
            let (block_id, block_offset) = guard.get_disk_inode_pos(0);
            (block_id, block_offset, Arc::clone(&guard.block_device))
        };
        Inode::new_tracked(block_id, block_offset, Arc::clone(efs), block_device)
    }
    /// Get inode by id
    pub fn get_disk_inode_pos(&self, inode_id: u32) -> (u32, usize) {
        let inode_size = core::mem::size_of::<DiskInode>();
        let inodes_per_block = (BLOCK_SZ / inode_size) as u32;
        let block_id = self.inode_area_start_block + inode_id / inodes_per_block;
        (
            block_id,
            (inode_id % inodes_per_block) as usize * inode_size,
        )
    }
    /// Get data block by id
    pub fn get_data_block_id(&self, data_block_id: u32) -> u32 {
        self.data_area_start_block + data_block_id
    }
    /// Allocate a new inode
    pub fn alloc_inode(&mut self) -> u32 {
        self.inode_bitmap.alloc(&self.block_device).unwrap() as u32
    }

    /// Allocate a data block
    pub fn alloc_data(&mut self) -> u32 {
        self.data_bitmap.alloc(&self.block_device).unwrap() as u32 + self.data_area_start_block
    }
    /// Deallocate a data block
    pub fn dealloc_data(&mut self, block_id: u32) {
        get_block_cache(block_id as usize, Arc::clone(&self.block_device))
            .lock()
            .modify(0, |data_block: &mut DataBlock| {
                data_block.iter_mut().for_each(|p| {
                    *p = 0;
                })
            });
        self.data_bitmap.dealloc(
            &self.block_device,
            (block_id - self.data_area_start_block) as usize,
        )
    }
    /// Count the data blocks that are not allocated
    pub fn free_data_blocks(&self) -> usize {
        // the bits past the data area are never allocated and not free blocks
        let outside = self.data_bitmap.maximum() - self.data_area_blocks as usize;
        self.data_bitmap.free_bits(&self.block_device) - outside
    }

    /// Deallocate an inode by its id
    pub fn dealloc_inode(&mut self, inode_id: u32) {
        self.inode_bitmap
            .dealloc(&self.block_device, inode_id as usize);
    }

    /// Recover inode id from its disk position
    pub fn get_inode_id(&self, block_id: u32, block_offset: usize) -> u32 {
        let inode_size = core::mem::size_of::<DiskInode>();
        let inodes_per_block = (BLOCK_SZ / inode_size) as u32;
        (block_id - self.inode_area_start_block) * inodes_per_block
            + (block_offset / inode_size) as u32
    }

    /// Increment the live-inode reference count for `inode_id`.
    pub(crate) fn inc_open(&mut self, inode_id: u32) {
        *self.open_inodes.entry(inode_id).or_insert(0) += 1;
    }

    /// Decrement the live-inode reference count; returns true when it reaches zero.
    pub(crate) fn dec_open(&mut self, inode_id: u32) -> bool {
        let count = self
            .open_inodes
            .get_mut(&inode_id)
            .expect("untracked inode");
        *count -= 1;
        if *count == 0 {
            self.open_inodes.remove(&inode_id);
            true
        } else {
            false
        }
    }

    /// Whether any live `Inode` handle currently references `inode_id`.
    pub(crate) fn is_open(&self, inode_id: u32) -> bool {
        self.open_inodes.contains_key(&inode_id)
    }
}
