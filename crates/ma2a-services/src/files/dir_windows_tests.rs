//! Tests for the Files service's directory handles on Windows.

use std::{
    cell::RefCell,
    collections::HashMap,
    fs,
    ops::ControlFlow,
    path::{Path, PathBuf},
};

use ma2a_core::service::ServiceError;

use super::Directory;
use crate::files::stop::Stop;

#[test]
fn no_directory_an_operation_holds_can_be_renamed() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-files-pin-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    let root = base.join("root");
    std::fs::create_dir_all(root.join("a").join("b"))?;

    let held = crate::files::resolve::walk(&root, &["a".to_owned(), "b".to_owned()])?;
    let renamed = [
        std::fs::rename(&root, base.join("moved")),
        std::fs::rename(root.join("a"), root.join("moved")),
        std::fs::rename(root.join("a").join("b"), root.join("a").join("moved")),
    ];

    drop(held);
    std::fs::remove_dir_all(&base)?;
    assert!(renamed.iter().all(Result::is_err), "{renamed:?}");
    Ok(())
}

fn skip_odd_on_first_pass(
    passes: &RefCell<HashMap<PathBuf, usize>>,
    dir: &Directory,
    visit: &mut dyn FnMut(Option<&str>) -> ControlFlow<()>,
) -> std::io::Result<()> {
    let pass = {
        let mut passes = passes.borrow_mut();
        let entry = passes.entry(dir.path().to_path_buf()).or_insert(0);
        let current = *entry;
        *entry += 1;
        current
    };
    let mut names = Vec::new();
    dir.for_each_name(|name| {
        names.push(name.map(str::to_owned));
        ControlFlow::Continue(())
    })?;
    names.sort();
    for (index, name) in names.iter().enumerate() {
        if pass == 0 && index % 2 == 1 {
            continue;
        }
        if visit(name.as_deref()).is_break() {
            break;
        }
    }
    Ok(())
}

fn temp_root(label: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-files-{label}-{}", std::process::id()));
    let _stale = fs::remove_dir_all(&base);
    fs::create_dir_all(&base)?;
    Ok(base)
}

type SkipRun = (Result<(), ServiceError>, PathBuf, HashMap<PathBuf, usize>);

fn remove_with_skips(
    root: &Path,
    name: &str,
    depth: usize,
) -> Result<SkipRun, Box<dyn std::error::Error>> {
    let dir = Directory::open_root(root)?;
    let key = dir.path().join(name);
    let passes = RefCell::new(HashMap::new());
    let result = dir.remove_tree_with(
        name,
        ((&Stop::default(), depth), &|d, visit| {
            skip_odd_on_first_pass(&passes, d, visit)
        }),
    );
    Ok((result, key, passes.into_inner()))
}

#[test]
fn remove_tree_clears_entries_skipped_during_enumeration() -> Result<(), Box<dyn std::error::Error>>
{
    let base = temp_root("win-skip")?;
    let tree = base.join("tree");
    fs::create_dir_all(tree.join("sub"))?;
    for name in ["a", "b", "c", "d"] {
        fs::write(tree.join(name), b"x")?;
    }
    for name in ["s0", "s1", "s2", "s3"] {
        fs::write(tree.join("sub").join(name), b"y")?;
    }

    let (result, key, passes) = remove_with_skips(&base, "tree", 8)?;
    assert_eq!(result, Ok(()));
    assert!(!tree.exists());
    assert_eq!(passes.get(&key), Some(&2));
    assert_eq!(passes.get(&key.join("sub")), Some(&2));

    fs::remove_dir_all(&base)?;
    Ok(())
}

#[test]
fn remove_tree_terminates_when_kept_entries_remain_after_skips()
-> Result<(), Box<dyn std::error::Error>> {
    let base = temp_root("win-skip-kept")?;
    let tree = base.join("tree");
    fs::create_dir_all(tree.join(".ma2a-downloads"))?;
    fs::write(tree.join(".ma2a-downloads/part"), b"p")?;
    for name in ["f0", "f1", "f2", "f3"] {
        fs::write(tree.join(name), b"x")?;
    }

    let (result, key, passes) = remove_with_skips(&base, "tree", 8)?;
    assert_eq!(result, Err(ServiceError::NotEmpty));
    assert_eq!(passes.get(&key), Some(&3));
    for name in ["f0", "f1", "f2", "f3"] {
        assert!(!tree.join(name).exists(), "{name} should be removed");
    }
    assert!(tree.join(".ma2a-downloads/part").exists());

    fs::remove_dir_all(&base)?;
    Ok(())
}

#[test]
fn remove_tree_terminates_at_depth_limit_after_skips() -> Result<(), Box<dyn std::error::Error>> {
    let base = temp_root("win-skip-depth")?;
    let tree = base.join("tree");
    fs::create_dir_all(tree.join("deep"))?;
    fs::write(tree.join("deep/far"), b"d")?;
    fs::write(tree.join("f0"), b"0")?;
    fs::write(tree.join("f1"), b"1")?;

    let (result, key, passes) = remove_with_skips(&base, "tree", 0)?;
    assert_eq!(result, Err(ServiceError::NotEmpty));
    assert_eq!(passes.get(&key), Some(&3));
    assert!(!tree.join("f0").exists());
    assert!(!tree.join("f1").exists());
    assert!(tree.join("deep/far").exists());

    fs::remove_dir_all(&base)?;
    Ok(())
}

#[test]
fn remove_tree_keeps_delete_pin_across_passes_and_until_deletion()
-> Result<(), Box<dyn std::error::Error>> {
    let base = temp_root("win-delete-pin")?;
    let tree = base.join("tree");
    let moved = base.join("moved");
    let replacement = base.join("replacement");
    fs::create_dir_all(&tree)?;
    fs::write(tree.join("f0"), b"0")?;
    fs::write(tree.join("f1"), b"1")?;
    fs::create_dir_all(&replacement)?;
    fs::write(replacement.join("sentinel"), b"keep")?;

    let dir = Directory::open_root(&base)?;
    let key = dir.path().join("tree");
    let passes = RefCell::new(HashMap::new());
    let mut attempts = 0_usize;
    let result = dir.remove_tree_with_before_delete(
        ("tree", &mut || {
            attempts += 1;
            assert!(
                fs::rename(&tree, &moved).is_err(),
                "tree must stay pinned without delete sharing on pass {attempts}"
            );
            assert!(
                fs::remove_dir(&tree).is_err(),
                "tree must not be removable by another handle on pass {attempts}"
            );
        }),
        ((&Stop::default(), 8), &|d, visit| {
            skip_odd_on_first_pass(&passes, d, visit)
        }),
    );

    assert_eq!(result, Ok(()));
    assert_eq!(attempts, 2);
    assert_eq!(passes.borrow().get(&key), Some(&2));
    assert!(!tree.exists());
    assert!(!moved.exists());
    assert_eq!(fs::read(replacement.join("sentinel"))?, b"keep");

    drop(dir);
    fs::remove_dir_all(&base)?;
    Ok(())
}

#[test]
fn classify_walk_child_treats_any_reparse_directory_as_leaf() {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    };

    assert_eq!(
        super::classify_walk_child(FILE_ATTRIBUTE_DIRECTORY),
        super::WalkChild::Directory
    );
    assert_eq!(
        super::classify_walk_child(FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT),
        super::WalkChild::Leaf
    );
    assert_eq!(
        super::classify_walk_child(FILE_ATTRIBUTE_REPARSE_POINT),
        super::WalkChild::Leaf
    );
    assert_eq!(
        super::classify_walk_child(FILE_ATTRIBUTE_NORMAL),
        super::WalkChild::Leaf
    );
}
