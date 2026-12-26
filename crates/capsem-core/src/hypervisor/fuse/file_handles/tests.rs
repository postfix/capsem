use super::*;
use std::path::PathBuf;

fn temp_share(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("capsem-fuse-test").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn alloc_and_remove() {
    let dir = temp_share("fh-alloc");
    std::fs::write(dir.join("f.txt"), b"x").unwrap();
    let file = std::fs::File::open(dir.join("f.txt")).unwrap();
    let mut fht = FileHandleTable::new();
    let fh = fht.alloc_file(file, 1, true, false, false).unwrap();
    assert!(fht.get_file(fh).is_some());
    fht.remove(fh);
    assert!(fht.get_file(fh).is_none());
}

#[test]
fn sequential_ids() {
    let dir = temp_share("fh-seq");
    std::fs::write(dir.join("a"), b"").unwrap();
    std::fs::write(dir.join("b"), b"").unwrap();
    let mut fht = FileHandleTable::new();
    let fh1 = fht
        .alloc_file(std::fs::File::open(dir.join("a")).unwrap(), 1, true, false, false)
        .unwrap();
    let fh2 = fht
        .alloc_file(std::fs::File::open(dir.join("b")).unwrap(), 1, true, false, false)
        .unwrap();
    assert_eq!(fh2, fh1 + 1);
}

#[test]
fn alloc_respects_limit() {
    let dir = temp_share("fh-limit");
    let metadata = std::fs::metadata(&dir).unwrap();
    use std::os::unix::fs::MetadataExt;
    let mut fht = FileHandleTable::with_limit(2);
    assert!(fht
        .alloc_dir(1, metadata.dev(), metadata.ino(), DirListing::default())
        .is_some());
    assert!(fht
        .alloc_dir(1, metadata.dev(), metadata.ino(), DirListing::default())
        .is_some());
    assert!(fht
        .alloc_dir(1, metadata.dev(), metadata.ino(), DirListing::default())
        .is_none());
}

#[test]
fn alloc_after_remove_under_limit() {
    let dir = temp_share("fh-remove-limit");
    let metadata = std::fs::metadata(&dir).unwrap();
    use std::os::unix::fs::MetadataExt;
    let mut fht = FileHandleTable::with_limit(1);
    let fh = fht
        .alloc_dir(1, metadata.dev(), metadata.ino(), DirListing::default())
        .unwrap();
    fht.remove(fh);
    assert!(fht
        .alloc_dir(1, metadata.dev(), metadata.ino(), DirListing::default())
        .is_some());
}

#[test]
fn directory_budget_is_shared_and_returned_on_remove() {
    let mut fht = FileHandleTable::new();
    fht.set_dir_budget(100);
    let mut listing = DirListing::default();
    listing.push(b"name", 7, 8, fht.dir_budget_remaining()).unwrap();
    let charged = listing.charged_bytes();
    let fh = fht.alloc_dir(1, 0, 0, listing).unwrap();
    assert_eq!(fht.dir_budget_remaining(), 100 - charged);
    fht.remove(fh);
    fht.remove(fh);
    assert_eq!(fht.dir_budget_remaining(), 100);
}

#[test]
fn an_open_file_is_found_by_its_handle_and_node_or_by_the_node_alone() {
    use std::os::unix::fs::MetadataExt;
    let dir = temp_share("fh-by-node");
    std::fs::write(dir.join("a"), b"a").unwrap();
    std::fs::write(dir.join("b"), b"bb").unwrap();
    let open = |name| std::fs::File::open(dir.join(name)).unwrap();
    let mut fht = FileHandleTable::new();
    let a = fht.alloc_file(open("a"), 7, true, false, false).unwrap();
    let b = fht.alloc_file(open("b"), 8, true, false, false).unwrap();
    let listing = fht.alloc_dir(9, 0, 0, DirListing::default()).unwrap();
    let size = |file: Option<&std::fs::File>| file.map(|file| file.metadata().unwrap().size());

    assert_eq!(size(fht.file_of(a, 7)), Some(1));
    // A guest names both; a handle of another node is not this node's file.
    assert!(fht.file_of(a, 8).is_none());
    assert!(fht.file_of(listing, 9).is_none());
    assert_eq!(size(fht.file_for_inode(8)), Some(2));
    assert!(fht.file_for_inode(9).is_none());
    fht.remove(b);
    assert!(fht.file_for_inode(8).is_none());
}
