//! Heaps in files, and pointers between heaps.
#![cfg(feature = "std")]
#![cfg(all(any(target_os = "linux", target_os = "macos"), not(miri)))]
use std::io::ErrorKind;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use paragc::{Fat, Handle, HandleSlot, Heap, Scope, ScopeGlobal, Segment, Slot, Trace, TypeSet, WordSlot, brand, word_pointer};

const THREADS: NonZeroUsize = NonZeroUsize::new(4).unwrap();
/// The tag of a pointer in a word
const TAG: u64 = 0xFFF9 << 48;
/// A child: what it is to do, and with which file
const TASK: &str = "PARAGC_IMAGE_TASK";
const FILE: &str = "PARAGC_IMAGE_FILE";

/// A place for the files of one test, deleted with them.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("paragc-image-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Trace)]
enum Kind {
    Plain,
    Marked { by: (u8, [u16; 3]) },
}

/// Something of everything a heap can hold and a file too.
#[derive(Trace)]
struct Node<'heap, 'scope> {
    value: u64,
    kind: Kind,
    next: Slot<'heap, 'scope, Node<'heap, 'scope>>,
    word: WordSlot<'heap, 'scope>,
    named: HandleSlot<'heap, 'scope, Name>,
    same: Option<Handle<'heap, 'scope, Name>>,
    text: Option<Slot<'heap, 'scope, Text>>,
}
brand!(NodeB = for<'heap, 'scope> Node<'heap, 'scope>);

#[derive(Trace)]
struct Name(u64);
brand!(NameB = for<'heap, 'scope> Name);

/// Behind a word only, so no edge says its type
#[derive(Trace)]
struct Hidden(u64);

/// Bytes behind it
#[derive(Trace)]
struct Text {
    len: usize,
}

impl Text {
    fn bytes(&self) -> &[u8] {
        // SAFETY: allocated with that many bytes behind it
        unsafe { std::slice::from_raw_parts((&raw const *self).add(1).cast(), self.len) }
    }
}

type Root<'heap> = ScopeGlobal<'heap, 'heap, NodeB>;

fn len_of(i: u64) -> usize {
    // Every 50th is large
    if i.is_multiple_of(50) { 100_000 } else { usize::try_from(i % 300).unwrap() }
}

/// A list of `n` nodes, first the one with the highest number.
fn list<'heap>(heap: &mut Heap<'heap>, n: u64) -> Root<'heap> {
    heap.scope(|s| {
        let mut next = None;
        for i in 0..n {
            // Garbage between them, so that there are holes and objects move
            s.alloc(Text { len: 0 });
            let name = s.alloc_handle(Name(i * 3));
            let hidden = s.alloc(Hidden(i * 7));
            let text = s.alloc_tail(Text { len: len_of(i) }, len_of(i), |tail| tail.fill(std::mem::MaybeUninit::new(i.to_le_bytes()[0])));
            let kind = if i % 2 == 0 { Kind::Plain } else { Kind::Marked { by: (1, [2, 3, i.to_le_bytes()[0].into()]) } };
            let word = WordSlot::new(TAG | hidden.as_ptr().expose_provenance() as u64);
            next = Some(s.alloc(Node { value: i, kind, next: next.into(), word, named: name.into(), same: Some(name), text: (i % 3 == 0).then(|| text.into()) }));
        }
        s.global(next.unwrap())
    })
}

fn check(heap: &mut Heap<'_>, root: &Root<'_>, n: u64) {
    // SAFETY: the brand is a phantom, and the root is of this heap
    let root: &Root<'_> = unsafe { &*(&raw const *root).cast() };
    heap.scope_shared(|s: &mut Scope<'_, '_>| {
        // SAFETY: as above
        let root = unsafe { &*(&raw const *root).cast() };
        let mut at = Some(s.scope_in::<NodeB>(root));
        for i in (0..n).rev() {
            let node = at.expect("the list is whole");
            assert_eq!(node.value, i);
            match node.kind {
                Kind::Plain => assert_eq!(i % 2, 0),
                Kind::Marked { by } => assert_eq!((i % 2, by), (1, (1, [2, 3, i.to_le_bytes()[0].into()]))),
            }
            let name = node.named.get().unwrap();
            assert_eq!((name.0, name.id()), (i * 3, node.same.unwrap().id()));
            // SAFETY: the word holds a Hidden
            assert_eq!(unsafe { &*word_pointer(node.word.get()).unwrap().cast::<Hidden>() }.0, i * 7);
            assert_eq!(node.text.is_some(), i % 3 == 0);
            if let Some(text) = node.text.as_ref().and_then(Slot::get) {
                assert!(text.bytes().len() == len_of(i) && text.bytes().iter().all(|&b| b == i.to_le_bytes()[0]));
            }
            at = node.next.get();
        }
        assert!(at.is_none());
    });
}

fn types() -> TypeSet {
    TypeSet::default().with::<Hidden>()
}

fn open<'heap>(segment: std::io::Result<Segment>) -> std::io::Result<(Heap<'heap>, Root<'heap>)> {
    // SAFETY: the files are written by these tests only, and the heaps of a test are not mixed up
    unsafe { Heap::open(THREADS, segment?, types()) }
}

/// Everything a heap does goes on in one that was opened: allocation into its holes, young, concurrent and full collections, moving.
fn use_it(heap: &mut Heap<'_>, root: &Root<'_>, n: u64) {
    check(heap, root, n);
    for round in 0..3 {
        heap.scope(|s| {
            for i in 0..20_000 {
                s.alloc(Name(i));
            }
        });
        match round {
            0 => heap.collect_young(),
            1 => assert!(heap.mark_concurrently()),
            _ => heap.shrink(),
        }
        heap.collect();
        check(heap, root, n);
    }
}

const NODES: u64 = 2_000;

fn child(task: &str, file: &Path) -> Command {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args(["--exact", "a_child", "--nocapture"]).env(TASK, task).env(FILE, file);
    c
}

/// What the other tests start as processes of their own; nothing by itself.
#[test]
fn a_child() {
    let (Ok(task), Some(file)) = (std::env::var(TASK), std::env::var_os(FILE)) else { return };
    let file = PathBuf::from(file);
    match task.as_str() {
        "dump" => Heap::new(THREADS, |mut heap| {
            let root = list(&mut heap, NODES);
            heap.dump(&file, &root).unwrap();
        }),
        "load" => {
            let (mut heap, root) = open(Segment::load(&file)).unwrap();
            use_it(&mut heap, &root, NODES);
        }
        "save" => Heap::new_in(THREADS, Segment::create(&file, 7).unwrap(), |mut heap| {
            let root = list(&mut heap, NODES);
            heap.save(&root).unwrap();
        }),
        "go on" => {
            let (mut heap, root) = open(Segment::open(&file)).unwrap();
            assert_eq!(heap.id(), 7);
            use_it(&mut heap, &root, NODES);
            heap.save(&root).unwrap();
        }
        // Ends with the heap open
        "die" => {
            let (mut heap, root) = open(Segment::open(&file)).unwrap();
            check(&mut heap, &root, NODES);
            std::process::abort();
        }
        _ => unreachable!(),
    }
}

fn run(task: &str, file: &Path) {
    let out = child(task, file).output().unwrap();
    assert!(out.status.success(), "{task}: {}", String::from_utf8_lossy(&out.stderr));
}

/// One process writes the heap, and others go on with it at the same time, each on its own.
#[test]
fn other_processes_load_a_dump() {
    let dir = Dir::new("load");
    let file = dir.file("heap");
    run("dump", &file);
    let before = std::fs::read(&file).unwrap();
    let children: Vec<_> = (0..4).map(|_| child("load", &file).spawn().unwrap()).collect();
    for mut c in children {
        assert!(c.wait().unwrap().success());
    }
    assert_eq!(dir.names(), ["heap"]);
    assert!(std::fs::read(&file).unwrap() == before, "loading leaves the file alone");
}

/// The heap stays in the file while one process after the other works in it.
#[test]
fn processes_take_turns_with_a_heap() {
    let dir = Dir::new("turns");
    let file = dir.file("heap");
    run("save", &file);
    for _ in 0..3 {
        run("go on", &file);
    }
    let (mut heap, root) = open(Segment::load(&file)).unwrap();
    use_it(&mut heap, &root, NODES);
}

/// Next to the heap that was written its addresses are taken, so the copies lie elsewhere and all their pointers are rewritten; copies of copies too.
#[test]
fn a_heap_can_be_loaded_somewhere_else() {
    let dir = Dir::new("elsewhere");
    let (first, second) = (dir.file("first"), dir.file("second"));
    Heap::new(THREADS, |mut heap| {
        let root = list(&mut heap, NODES);
        heap.dump(&first, &root).unwrap();
        // The heap itself goes on as before
        use_it(&mut heap, &root, NODES);
        let (mut a, in_a) = open(Segment::load(&first)).unwrap();
        let (mut b, in_b) = open(Segment::load(&first)).unwrap();
        assert_eq!((a.id(), b.id()), (heap.id(), heap.id()));
        use_it(&mut a, &in_a, NODES);
        a.dump(&second, &in_a).unwrap();
        let (mut c, in_c) = open(Segment::load(&second)).unwrap();
        for (heap, root) in [(&mut a, &in_a), (&mut b, &in_b), (&mut c, &in_c)] {
            use_it(heap, root, NODES);
        }
    });
}

/// What the root does not lead to is written as well, and dies when the heap that was opened is collected. Accounts are right from the start.
#[test]
fn only_the_root_is_kept() {
    let dir = Dir::new("root");
    let file = dir.file("heap");
    Heap::new(THREADS, |mut heap| {
        let (root, _other) = (list(&mut heap, 1), list(&mut heap, NODES));
        heap.dump(&file, &root).unwrap();
        let (mut loaded, root) = open(Segment::load(&file)).unwrap();
        assert_eq!((loaded.effective(), loaded.used()), (heap.effective(), heap.used()));
        loaded.collect();
        check(&mut loaded, &root, 1);
        let small = Heap::new(THREADS, |mut heap| {
            let _root = list(&mut heap, 1);
            heap.collect();
            heap.effective()
        });
        assert_eq!(loaded.effective(), small);
        drop(root);
        loaded.collect();
        assert_eq!(loaded.effective(), 0);
    });
}

#[derive(Trace)]
struct Boxed(Box<u64>);

#[derive(Trace)]
struct Holds<'heap, 'scope>(Slot<'heap, 'scope, Boxed>);
brand!(HoldsB = for<'heap, 'scope> Holds<'heap, 'scope>);

/// An object with parts outside the heap: the dump is refused and names it, leaves nothing, and works once the object is gone.
#[test]
fn what_is_outside_the_heap_cannot_be_written() {
    let dir = Dir::new("outside");
    let file = dir.file("heap");
    Heap::new(THREADS, |mut heap| {
        let root = heap.scope(|s| s.global::<HoldsB>(s.alloc(Holds(s.alloc(Boxed(Box::new(1))).into()))));
        let e = heap.dump(&file, &root).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidInput);
        assert!(e.to_string().contains("Boxed"), "{e}");
        assert!(dir.names().is_empty(), "{:?}", dir.names());
        heap.scope(|s| s.scope_in(&root).0.set(s, None));
        heap.dump(&file, &root).unwrap();
    });
}

/// The error of opening `file`.
fn refused(file: &Path) -> std::io::Error {
    open(Segment::load(file)).map(|_| ()).unwrap_err()
}

#[test]
fn unknown_types_and_wrong_roots_are_refused() {
    let dir = Dir::new("types");
    let file = dir.file("heap");
    run("dump", &file);
    // SAFETY: as in `open`
    let e = unsafe { Heap::open::<NodeB>(THREADS, Segment::load(&file).unwrap(), TypeSet::default()) }.map(|_| ()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidData);
    assert!(e.to_string().contains("Hidden"), "no edge says what is behind a word: {e}");
    // SAFETY: as above
    let e = unsafe { Heap::open::<NameB>(THREADS, Segment::load(&file).unwrap(), types().with::<Node<'_, '_>>()) }.map(|_| ()).unwrap_err();
    assert!(e.to_string().contains("is not a") && e.to_string().contains("Name"), "{e}");
}

#[test]
fn damaged_files_are_refused() {
    let dir = Dir::new("damaged");
    let (file, bad) = (dir.file("heap"), dir.file("bad"));
    run("dump", &file);
    let good = std::fs::read(&file).unwrap();
    let mut cases = vec![("empty", Vec::new(), ErrorKind::UnexpectedEof), ("zeros", vec![0; 4096], ErrorKind::InvalidData), ("cut off", good[..good.len() - 8].to_vec(), ErrorKind::InvalidData)];
    // In the head: the magic, the layout, the number, the end, the tables' length and their sum; in the tables: the first and the last word
    for at in [0, 8, 20, 32, 40, 48, good.len() - 8] {
        let mut bytes = good.clone();
        bytes[at + 1] ^= 0x55;
        cases.push(("changed", bytes, ErrorKind::InvalidData));
    }
    for (what, bytes, kind) in cases {
        std::fs::write(&bad, bytes).unwrap();
        assert_eq!(refused(&bad).kind(), kind, "{what}");
    }
    std::fs::write(&bad, good).unwrap();
    assert!(open(Segment::load(&bad)).is_ok());
}

/// A heap that was not saved cannot be opened: neither one just made, nor one whose process died, nor one that was dropped.
#[test]
fn a_heap_that_was_not_saved_is_refused() {
    let dir = Dir::new("unsaved");
    let file = dir.file("heap");
    Heap::new_in(THREADS, Segment::create(&file, 1).unwrap(), |mut heap| {
        let root = list(&mut heap, 10);
        check(&mut heap, &root, 10);
        assert_eq!(refused(&file).kind(), ErrorKind::WouldBlock, "it is in use");
        assert_eq!(Segment::open(&file).map(|_| ()).unwrap_err().kind(), ErrorKind::WouldBlock);
        assert_eq!(Segment::create(&file, 1).map(|_| ()).unwrap_err().kind(), ErrorKind::AlreadyExists);
    });
    assert!(refused(&file).to_string().contains("not saved"));
    std::fs::remove_file(&file).unwrap();
    run("save", &file);
    assert!(!child("die", &file).output().unwrap().status.success());
    assert!(refused(&file).to_string().contains("not saved"));
}

/// While someone reads the file nobody may write to it, but many may read.
#[test]
fn readers_keep_writers_out() {
    let dir = Dir::new("readers");
    let file = dir.file("heap");
    run("save", &file);
    let (a, b) = (Segment::load(&file).unwrap(), Segment::load(&file).unwrap());
    assert_eq!(Segment::open(&file).map(|_| ()).unwrap_err().kind(), ErrorKind::WouldBlock);
    drop((a, b));
    // Opening it and leaving it at that changes nothing
    drop(Segment::open(&file).unwrap());
    run("go on", &file);
}

#[test]
fn only_a_heap_in_a_file_can_be_saved() {
    Heap::new_in(THREADS, Segment::anonymous(3).unwrap(), |mut heap| {
        assert_eq!(heap.id(), 3);
        let root = list(&mut heap, 10);
        assert_eq!(heap.save(&root).unwrap_err().kind(), ErrorKind::Unsupported);
    });
    // SAFETY: nothing is opened
    let e = unsafe { Heap::open::<NodeB>(THREADS, Segment::anonymous(3).unwrap(), types()) }.map(|_| ()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidInput);
}

/// Counts what dies; the count is outside the heap, so this is not for files.
struct Counted(Arc<AtomicU32>);

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

// SAFETY: no edges
unsafe impl Trace for Counted {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut paragc::Tracer<'_>) {}
}
brand!(CountedB = for<'heap, 'scope> Counted);

#[derive(Trace)]
struct Link {
    to: Fat<NameB>,
}
brand!(LinkB = for<'heap, 'scope> Link);

/// A fat pointer finds its object wherever that has moved, in its own heap only, and keeps nothing alive.
#[test]
fn fat_pointers_say_which_heap() {
    let heap = |id| {
        // SAFETY: what is mixed up here on purpose is only fat pointers
        unsafe { Heap::new_unchecked_in(THREADS, Segment::anonymous(id).unwrap()) }
    };
    let (mut a, mut b) = (heap(1), heap(2));
    let dead = Arc::new(AtomicU32::new(0));
    let (kept, fat, lost) = a.scope(|s| {
        // Sparse blocks, so that what lives moves
        let all: Vec<_> = (0..20_000).map(|i| s.alloc(Name(i))).collect();
        let name = all[12_345];
        (all.iter().step_by(345).map(|&n| s.global::<NameB>(n)).chain([s.global::<NameB>(name)]).collect::<Vec<_>>(), s.fat::<NameB>(name), s.fat::<CountedB>(s.alloc(Counted(Arc::clone(&dead)))))
    });
    assert_eq!((fat.heap(), size_of_val(&fat)), (1, 12));
    let link: ScopeGlobal<'_, '_, LinkB> = b.scope(|s| {
        assert!(s.thin(fat).is_none(), "not of this heap");
        s.global(s.alloc(Link { to: fat }))
    });
    let place = a.scope(|s| s.thin(fat).unwrap().as_ptr().addr());
    for _ in 0..3 {
        a.collect();
        b.collect();
        let to = b.scope(|s| s.scope_in(&link).to);
        a.scope(|s| assert_eq!(s.thin(to).unwrap().0, 12_345));
    }
    assert_ne!(place, a.scope(|s| s.thin(fat).unwrap().as_ptr().addr()), "it moved meanwhile");
    assert_eq!(dead.load(Ordering::Relaxed), 1);
    a.scope(|s| assert!(s.thin(lost).is_none(), "a pointer keeps nothing alive"));
    drop(kept);
    a.collect();
    a.scope(|s| {
        assert!(s.thin(fat).is_none());
        // Its entry is used again, for something of another type and of the same
        s.alloc_handle(Hidden(1));
        s.alloc_handle(Hidden(2));
        assert!(s.thin(fat).is_none());
    });
}

/// An entry used again belongs to the new object alone, even one of the same type, and also after the heap was in a file.
#[test]
fn fat_pointers_never_find_another_object() {
    let dir = Dir::new("again");
    let path = dir.file("names");
    let one = |s: &Scope<'_, '_>, i| {
        let name = s.alloc(Name(i));
        s.fat::<NameB>(name)
    };
    let entry = |fat: Fat<NameB>| format!("{fat:?}").split(':').nth(1).unwrap().to_owned();
    let mut old = Vec::new();
    Heap::new_in(THREADS, Segment::create(&path, 30).unwrap(), |mut heap| {
        for i in 0..5 {
            let fat = heap.scope(|s| {
                let fat = one(s, i);
                assert_eq!(s.thin(fat).unwrap().0, i);
                assert!(old.iter().all(|&dead| s.thin(dead).is_none() && dead != fat));
                fat
            });
            assert!(old.iter().all(|&dead| entry(dead) == entry(fat)), "the entry is used again");
            old.push(fat);
            // Entries end in full collections
            heap.collect();
        }
        let root = heap.scope(|s| s.global::<NameB>(s.alloc(Name(100))));
        heap.save(&root).unwrap();
    });
    // SAFETY: as in `open`
    let (heap, _root) = unsafe { Heap::open::<NameB>(THREADS, Segment::load(&path).unwrap(), TypeSet::default()) }.unwrap();
    heap.scope_shared(|s| {
        let fat = one(s, 6);
        assert_eq!((entry(fat), s.thin(fat).unwrap().0), (entry(old[0]), 6));
        assert!(old.iter().all(|&dead| s.thin(dead).is_none()));
    });
}

/// Fat pointers in files: both heaps are written, and opened somewhere else.
#[test]
fn fat_pointers_outlive_their_process() {
    let dir = Dir::new("fat");
    let (names, links) = (dir.file("names"), dir.file("links"));
    Heap::new_in(THREADS, Segment::create(&names, 10).unwrap(), |mut a| {
        let (name, fat) = a.scope(|s| {
            let name = s.alloc(Name(5));
            (s.global::<NameB>(name), s.fat::<NameB>(name))
        });
        Heap::new_in(THREADS, Segment::create(&links, 20).unwrap(), |mut b| {
            let link = b.scope(|s| s.global::<LinkB>(s.alloc(Link { to: fat })));
            b.save(&link).unwrap();
        });
        a.save(&name).unwrap();
    });
    // SAFETY: as in `open`
    let (mut b, link) = unsafe { Heap::open::<LinkB>(THREADS, Segment::load(&links).unwrap(), TypeSet::default()) }.unwrap();
    // SAFETY: as above
    let (mut a, _name) = unsafe { Heap::open::<NameB>(THREADS, Segment::load(&names).unwrap(), TypeSet::default()) }.unwrap();
    let to = b.scope(|s| s.scope_in(&link).to);
    assert_eq!(to.heap(), a.id());
    a.scope(|s| assert_eq!(s.thin(to).unwrap().0, 5));
}
