//! Shared memory that belongs to its path and to no process. Child processes are this test program itself, running only the `child` test with [`PATH`] set.
#![cfg(all(any(target_os = "linux", target_os = "macos"), not(miri)))]

use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use paragc::{Segment, SegmentSpace};

/// Environment variables of a child: the segment's path; stay until killed when the other one is set
const PATH: &str = "PARAGC_SEGMENT";
const STAY: &str = "PARAGC_STAY";
/// Where the tests keep a word, and one that needs memory of its own
const FIRST: usize = Segment::HEADER;
const FAR: usize = 64 * Segment::PAGE;
const VALUE: u64 = 0x5eed;
const DEADLINE: Duration = Duration::from_secs(10);

/// A directory of its own (the markers in it belong to one test only).
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = if cfg!(target_os = "linux") { PathBuf::from("/dev/shm") } else { std::env::temp_dir() }.join(format!("paragc-segment-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn len(&self) -> usize {
        std::fs::read_dir(&self.0).unwrap().count()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The word at `offset`, which has memory.
fn word(segment: &Segment, offset: usize) -> &AtomicU64 {
    // SAFETY: aligned, committed by the caller, and only ever used as an atomic
    unsafe { segment.window().add(offset).cast().as_ref() }
}

fn create(space: &SegmentSpace, path: &std::path::Path) -> std::io::Result<Segment> {
    // SAFETY: the first page has memory
    Segment::create(space, path, |window| unsafe { window.add(FIRST).cast().write(VALUE) })
}

fn kind<T>(r: std::io::Result<T>) -> Option<ErrorKind> {
    r.err().map(|e| e.kind())
}

/// Does nothing unless started as a child.
#[test]
fn child() {
    let Some(path) = std::env::var_os(PATH) else { return };
    let segment = create(&SegmentSpace::reserve().unwrap(), path.as_ref()).unwrap();
    segment.commit(FAR, Segment::PAGE).unwrap();
    word(&segment, FAR).store(segment.number() as u64 + 1, Ordering::Release);
    while std::env::var_os(STAY).is_some() {
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn spawn(path: &std::path::Path, stay: bool) -> Child {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "child", "-q"]).env(PATH, path);
    if stay {
        cmd.env(STAY, "1");
    }
    cmd.stdout(std::process::Stdio::null()).spawn().unwrap()
}

/// Open the segment a child makes as soon as it can be opened; it must be complete then.
fn open_when_there(space: &SegmentSpace, path: &std::path::Path) -> Segment {
    let start = Instant::now();
    loop {
        match Segment::open(space, path) {
            Ok(segment) => {
                assert_eq!(word(&segment, FIRST).load(Ordering::Acquire), VALUE, "a segment that can be opened is complete");
                return segment;
            }
            Err(e) => assert_eq!(e.kind(), ErrorKind::NotFound, "a segment is there complete or not at all"),
        }
        assert!(start.elapsed() < DEADLINE);
    }
}

#[test]
fn outlives_the_process_that_made_it() {
    let dir = Dir::new("outlives");
    for stay in [false, true] {
        let path = dir.file("segment");
        let mut kid = spawn(&path, stay);
        if stay {
            let seen = open_when_there(&SegmentSpace::reserve().unwrap(), &path);
            let start = Instant::now();
            // The far word may have no memory yet: look at the file's length first
            while seen.file().unwrap().metadata().unwrap().len() <= FAR as u64 || word(&seen, FAR).load(Ordering::Acquire) == 0 {
                assert!(start.elapsed() < DEADLINE);
                std::thread::sleep(Duration::from_millis(1));
            }
            drop(seen);
            kid.kill().unwrap();
            kid.wait().unwrap();
        } else {
            assert!(kid.wait().unwrap().success());
        }
        // Nobody has it now. Another mapping, at another address, finds what was stored
        let segment = Segment::open(&SegmentSpace::reserve().unwrap(), &path).expect("it does not go with its maker");
        assert_eq!(word(&segment, FIRST).load(Ordering::Acquire), VALUE);
        assert_eq!(word(&segment, FAR).load(Ordering::Acquire), segment.number() as u64 + 1);
        segment.unlink().unwrap();
        assert_eq!(dir.len(), 0, "file and marker are gone");
    }
}

#[test]
fn ends_only_when_unlinked() {
    let dir = Dir::new("unlink");
    let path = dir.file("segment");
    let (sa, sb) = (SegmentSpace::reserve().unwrap(), SegmentSpace::reserve().unwrap());
    drop(create(&sa, &path).unwrap());
    let a = Segment::open(&sa, &path).unwrap();
    assert_eq!(kind(Segment::open(&sa, &path)), Some(ErrorKind::AddrInUse), "one mapping of it in a space");
    let b = Segment::open(&sb, &path).unwrap();
    assert_eq!((a.number(), a.incarnation()), (b.number(), b.incarnation()));
    assert_ne!(a.window(), b.window());
    // Taken paths are refused, and a failed creation leaves nothing
    let before = dir.len();
    assert_eq!(kind(create(&sa, &path)), Some(ErrorKind::AlreadyExists));
    assert_eq!(dir.len(), before);
    a.unlink().unwrap();
    assert!(!b.is_linked(), "the other mapping learns of it");
    b.unlink().expect("unlinking again does nothing");
    assert_eq!(dir.len(), 0);
    // Both still share the memory, but nobody new gets in
    word(&a, FIRST).store(7, Ordering::Release);
    assert_eq!(word(&b, FIRST).load(Ordering::Acquire), 7);
    let other = SegmentSpace::reserve().unwrap();
    assert_eq!(kind(Segment::open(&other, &path)), Some(ErrorKind::NotFound));
    assert_eq!(kind(Segment::open_fd(&other, a.file().unwrap().try_clone().unwrap().into())), Some(ErrorKind::NotFound));
    // The path is free for another, which the old one's mapping does not touch
    let fresh = create(&other, &path).unwrap();
    assert_ne!(fresh.incarnation(), a.incarnation());
    a.unlink().unwrap();
    assert!(path.exists() && fresh.is_linked());
    // By path, without mapping it
    Segment::unlink_path(&path).unwrap();
    assert!(!fresh.is_linked());
    assert_eq!(kind(Segment::unlink_path(&path)), Some(ErrorKind::NotFound));
}

#[test]
fn what_is_no_segment_is_left_alone() {
    let dir = Dir::new("junk");
    let space = SegmentSpace::reserve().unwrap();
    for (name, bytes, expected) in [("zeros", vec![0u8; Segment::PAGE], ErrorKind::InvalidData), ("short", vec![1u8; 3], ErrorKind::UnexpectedEof)] {
        let path = dir.file(name);
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(kind(Segment::open(&space, &path)), Some(expected));
        assert_eq!(kind(Segment::unlink_path(&path)), Some(expected));
        assert!(path.exists());
    }
}

#[test]
fn numbers_are_unique_in_a_directory_and_stale_ones_are_used_again() {
    const KIDS: usize = 8;
    let dir = Dir::new("numbers");
    // Made at the same moment by several processes
    let kids: Vec<Child> = (0..KIDS).map(|i| spawn(&dir.file(&i.to_string()), false)).collect();
    for mut kid in kids {
        assert!(kid.wait().unwrap().success());
    }
    let space = SegmentSpace::reserve().unwrap();
    let open: Vec<Segment> = (0..KIDS).map(|i| Segment::open(&space, &dir.file(&i.to_string())).expect("all fit into one space, so no two have the same number")).collect();
    // A file deleted by hand, and a marker cut short by a kill, leave numbers that are used again
    let stale = [open[2].number(), open[5].number()];
    std::fs::remove_file(dir.file("2")).unwrap();
    std::fs::remove_file(dir.file("5")).unwrap();
    std::fs::write(dir.file(&format!(".paragc-{}", stale[1])), "").unwrap();
    std::fs::write(dir.file(&format!(".paragc-{}.new", stale[1])), "half made").unwrap();
    drop(open);
    let mut again = [create(&space, &dir.file("x")).unwrap().number(), 0];
    again[1] = create(&space, &dir.file("y")).unwrap().number();
    let mut stale = stale;
    stale.sort_unstable();
    assert_eq!(again, stale);
    assert_eq!(dir.len(), 2 * KIDS, "a file and a marker each, nothing half made");
}

#[test]
fn fixed_spaces_agree_on_addresses() {
    let dir = Dir::new("fixed");
    let path = dir.file("segment");
    let space = SegmentSpace::reserve_fixed().unwrap();
    assert!(SegmentSpace::reserve_fixed().is_err(), "a process has one");
    let segment = create(&space, &path).unwrap();
    let at = segment.window();
    assert!(segment.is_fixed());
    drop((segment, space));
    let space = SegmentSpace::reserve_fixed().unwrap();
    assert_eq!(Segment::open(&space, &path).unwrap().window(), at);
    // Without a file there is nothing to unlink, and it goes with its mapping
    let anonymous = Segment::anonymous(&space, |_| ()).unwrap();
    assert_eq!(kind(anonymous.unlink()), Some(ErrorKind::Unsupported));
    word(&anonymous, FAR).store(1, Ordering::Release);
    anonymous.punch(FAR, Segment::PAGE);
    assert_eq!(word(&anonymous, FAR).load(Ordering::Acquire), 0, "what is given back reads as zeros");
}
