# Design decisions of the Rust version

The Python version is the reference. This file explains the places where Rust
needs a different design, and why.

## Start with a macro

`import samantha` starts the Python resident. Rust runs no code when a crate is
linked, short of tricks with constructor sections, which run before the
standard library is ready and cannot know which package they are in.
`samantha::start!()` is one visible line, and a macro can read the caller's
`CARGO_MANIFEST_DIR` and `file!()`. These name the project root and the entry
file with no guess.

The project root is the package and not the workspace. A workspace can hold
many programs, and each needs its own memory.

## See the output in write(2)

The Python version replaces `sys.stdout`. Rust has no such place: `println!`
goes to a private handle of the standard library. Two other ways were
considered. A pipe over file descriptors 1 and 2 changes the program: it is not a
terminal any more, output that is still in the pipe is lost in a crash, and a
slow reader blocks the writer. Macros or a logger of our own would miss every
`println!` in the program and its dependencies.

So the crate defines `write` and `writev`, and the linker binds the standard
library to them. This holds for debug, release, fat LTO, and static musl
builds. The hook does the real write first, with a raw system call on Linux and
the next `write` in line on macOS, and then copies the bytes into a fixed ring.
It can run in a signal handler or while the allocator holds a lock. For that
reason it does not allocate, it gives up on its own lock after a bounded number
of tries, and it keeps `errno`. When the ring is full or the lock is taken, the copy
is lost, the program's output is not, and Samantha prints a warning the first
time.

At startup Samantha writes one byte to a pipe of her own through the standard
library. If the hook does not see it, she says that she cannot watch the
output. The hook is a default feature, so a program with its
own `write` can leave it out.

At the end of the process an `atexit` function reads what is left in the ring
and removes the socket files. It compares the process id first, because a
forked child runs the same function and must not delete the parent's files.

## Find the statics in the debug information

Python can walk the live objects of a program. Rust keeps no type information,
but the debug information describes every static: its address and the exact
layout of its type. `debuginfo.rs` reads it with `gimli` and `object`, for the
project's own crates only, on a thread of its own. For Samantha's own test
program that takes about 0.1 s in a release build and 1 s in a debug build.

Stack variables and heap objects have a description too, but a value on a
thread's stack can move or end at any moment, and no lock protects it. They are
left out.

A write must be sound, so `live.rs` accepts few targets. It writes an atomic
with an atomic store. It writes data in a standard `Mutex` or `RwLock` only
while it holds that lock, which it takes with a bounded try. It checks that the
new bits are a valid value of the type: `true` or `false`, a variant that
exists, an integer in range. Types with rules of their own, such as `NonZero`
or a map, are not entered. Everything else is read-only. That includes the
fields next to a raw pointer, since unsafe code can trust a length or an index
there. Unions and misaligned parts of packed structs are left alone.

While she holds one lock she waits only 10 ms for a second one inside it. Then
she lets go of both and tries again, because the program can take the two in the
other order. A panic in her own code is caught before the guard is dropped, so it
does not poison the program's lock.

This depends on the layout of `Mutex` and `RwLock` in one way: the address of
the static is the address of the lock, and the debug information says where its
data is. The lock itself is taken through the standard library.

On macOS the debug information is in the object files that the linker used, and
the symbol table lists them. The reader follows that list, also into `.rlib`
archives. It was checked on Linux with a real arm64 program, linked by
`rust-lld`: the statics and addresses it found were those that `llvm-nm`
prints. `SAMANTHA_TEST_PROGRAM` and `SAMANTHA_TEST_ROOT` point the test
`reads_a_given_program` at such a file.

An optimizer may replace a static that nothing writes with a constant. Then the
variable is not in the program, or a change of it has no effect. `#[used]`
keeps it. The README says so, because Samantha cannot detect every such case.

## Fewer operations

The planner has `search`, `inspect`, `set`, `call`, `emit`, and `revert`. The
Python version also has `append`, `enqueue`, `intercept`, and `rewrite_output`.
In Rust a call is a fixed jump, or no call at all after inlining, so there is
nothing to intercept. An imitation that works for some functions would make the
receipts unreliable. The four operations are absent from the schema and from
the prompt, so the model cannot plan with them. The lifetime `one_shot` is
absent for the same reason: only an interceptor used it.

`call` reaches functions that the program registered with `samantha::action`.
The debug information has the address of every function, but not enough about
its arguments and their ownership to call it safely.

## Threads

Samantha has no async runtime. A few plain threads do the work: one reads the
output, one talks to the model, one serves the chat, and short ones run act
turns. A line of output never waits for the model. Setters and actions run on
these threads under `catch_unwind`, so a panic in one is an error in the
receipt and not the end of a thread.

## Differences in what she notices

- A Rust logger prints `WARN` where Python prints `WARNING`, and a panic says
  `panicked at`. Both count as new kinds of trouble, and a panic ends the
  `until_failure` changes.
- Terminal color codes are removed before a line is read.
- `nan` and `inf` must be whole words. The Python pattern also takes
  `level: info` for infinity.

## Dependencies

`gimli` and `object` read the debug information, `ureq` with `rustls` talks to
the model, and `serde_json`, `regex`, `sha2`, and `libc` do what their names
say. TLS uses `ring`. The other choice, `aws-lc`, builds much more C code and
needs a cross compiler for musl. `ring` has no post-quantum key exchange, and
`rustls` marks it as deprecated for that. The certificates come from the
operating system, so a company proxy works.

The minimum Rust version is 1.85, checked with that toolchain.
