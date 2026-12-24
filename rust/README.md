# Samantha for Rust

Samantha lives inside your Rust program. Add one line to `main`: she reads the
source, watches what the program prints, notices when a goal is not met, and,
if you let her, changes the running program to meet it. You do not restart the
program or start it through a wrapper.

This is a port of the [Python version](../README.md). The settings, the memory
folder, and the chat are the same, so one `samantha` command can talk to both.
Rust has no introspection at run time, so she can change less in a Rust
program than in a Python program: see
[what she can change](#what-samantha-can-change).

## Install

You need Rust 1.85 or newer on Linux or macOS, and an OpenAI API key. The crate
is not on crates.io. In your program's `Cargo.toml`:

```toml
[dependencies]
samantha = { git = "https://github.com/gharman/samantha" }
```

Then start her in the first line of `main`:

```rust
use std::sync::Mutex;

// daemon: goal: every region reaches fidelity 0.95
// daemon: RARE_WEIGHT is fair game within 0.1 to 5.0

static RARE_WEIGHT: Mutex<f64> = Mutex::new(1.0);

fn main() {
    samantha::start!();
    loop {
        let weight = *RARE_WEIGHT.lock().unwrap(); // the lock is free during the training
        let fidelity = train(weight);
        println!("fidelity: {fidelity:.3} (target 0.95)"); // a metric with a target
    }
}
```

Put `OPENAI_API_KEY` in a `.env` file in your package folder, or in the
environment. Samantha sends your project's source, its output, and live values
to the model API. By default she only gives advice. `SAMANTHA=act` lets her
change the program, and `SAMANTHA_AUTONOMY=goal` lets her do it without being
asked.

If she cannot start, your program runs on, and she prints one line that says
why. `SAMANTHA=off` turns her off completely.

## Demo: Samantha fixes a training run

From the root of this repository:

```console
export OPENAI_API_KEY=sk-...
export SAMANTHA=act SAMANTHA_AUTONOMY=goal SAMANTHA_AUTONOMY_DWELL=90
cargo run --manifest-path rust/Cargo.toml -p training-run
```

A small network learns a function in rounds of 1 s. One region of the data,
`rare`, never trains: its share of a batch of 96 points is 0.96 of a point, and
that is rounded down to none. The total loss looks fine, but `fidelity/rare`
stays near 0.53 and its target is 0.95. At about round 28 Samantha notices it.
When she raises the sampling weight of the region to between 4 and 5, each
batch gets 3 or 4 rare points, and `fidelity/rare` passes 0.95 after 11 to 24 more rounds
(measured with four seeds).

## Tell Samantha what you want

A `// daemon:` comment is an instruction to her, in any source file of the
package. A comment that starts with `goal:` sets the goal, and so does
`SAMANTHA_GOAL` or a call of `samantha::goal("...")`. Directives are
instructions to the model. The code does not enforce them.

She understands metrics in the output such as `loss: 0.41`, `loss=0.41`, or
`loss/rare: 0.05`. A target on the same line, `(target 0.95)`, tells her which
gap to watch. A flat metric below its target wakes her, and so do NaN, a new
kind of warning, a panic, and a stall.

## What Samantha can change

A knob that you declare is the best way, because the code checks its bounds:

```rust
static BATCH: AtomicU32 = AtomicU32::new(32);

samantha::expose("batch", &BATCH, (1, 256));
samantha::expose_with(
    "rate",
    || *RATE.lock().unwrap(),
    |rate| *RATE.lock().unwrap() = rate,
    0.0..=1.0,
);
```

`expose` takes any atomic, in a `static` or in an `Arc`. `expose_with` takes a
function that reads the value and one that sets it, for a number, a `bool`, or
a `String`. They run on Samantha's threads.

She also finds the statics of your package that you did not declare. She reads
their names, addresses, and types from the program's debug information, and
she can change an atomic, or a value inside a `Mutex` or a `RwLock` from the
standard library: numbers, `bool`, `String`, enums without data, and these as
fields of your structs. There is no bounds check on this path. She holds the
lock while she writes, and she never writes a value that is not valid for the
type. She waits at most 1 s for a lock, so do not hold one during long work:
copy the value out first, as in the example above. She also holds each lock for a
moment when she reads the map, so a `try_lock` in your program can fail then.

Some data is read-only for her: a `static` with no lock around it, and the fields
next to a raw pointer in a struct of yours, because unsafe code can depend on
them. She does not enter unions, types of other crates, and locks such as those of
`parking_lot`.

`cargo build` includes the debug information. A release build does not, unless
you add this:

```toml
[profile.release]
debug = true
```

Without it she says so in one line at startup and uses only the declared
knobs. An optimized build also replaces a static that your program never
changes with its value. Put `#[used]` on such a static, or declare it as a
knob.

She can call only the functions that you register:

```rust
samantha::action("save", "Write a snapshot. Argument: path (string).", |args| {
    let path = args.get(0, "path").and_then(|p| p.as_str()).ok_or("path is missing")?;
    save(path).map_err(|error| error.to_string())?;
    Ok(format!("wrote {path}").into())
});
```

Local variables, fields of objects on the heap that no static holds, and all
other functions are out of her reach. The Python version can also intercept
calls, append to lists, put items in queues, and rewrite output lines. This
version cannot. Paths with the parts `eval`, `seed`, `test`, `tests`, `ckpt`,
or `checkpoint` are protected in both versions.

Each change is in the journal and has a lifetime: `process`, `temporary`
(it ends after a time), or `until_failure` (it ends at NaN, an error line, or a
panic). `undo the last change` in the chat reverts it. The effects of an action
cannot be reverted.

## Talk to Samantha

```console
cargo install --git https://github.com/gharman/samantha samantha
samantha
```

Type `help`, or a question. With more than one program running, `samantha --list`
shows them and `samantha --pid 1234` chooses one. The command from the Python
version works too.

To show her messages in your own program:

```rust
samantha::on_message(|message| status_bar(&message.kind, &message.text));
```

`samantha::event("...")` puts a fact in her journal, and `samantha::silence(30)`
pauses her findings for 30 minutes.

## Settings

The settings have the same names, defaults, and `.env` rules as in the
[Python guide](../docs/GUIDE.md#settings-env-and-the-environment). The only one
that does nothing here is `SAMANTHA_ARM_CHILDREN`. The guide also explains
[miss lines](../docs/GUIDE.md#miss-lines) and
[slack lines](../docs/GUIDE.md#slack-lines), which let her react to a line of
output in less than a second. The project root is the folder of the package that
calls `start!()`: other packages of a workspace are not part of her view.

## Limits

She sees what your program prints through the Rust standard library:
`println!`, `eprintln!`, panic messages, and loggers that write to the
terminal. She does not see a C library that prints through its own buffers, a
child process, or a log file.

To see the output, the crate defines the C functions `write` and `writev` for
your program. The real write happens first and is not changed. If another
library in the program does the same, turn it off with
`default-features = false`. She then sees no output and says so.

A program that ends with a signal (Ctrl-C with no handler, `kill`) does not
remove its socket files. The `samantha` command removes them the next time.
With `panic = "abort"`, a bug in Samantha would end your program too. If your
program turns itself into a daemon with `fork`, call `start!()` after that,
because a forked child has none of her threads.

The tests run on Linux, with glibc and with musl. The macOS code compiles, but
nobody has run it on a Mac yet. Windows is not supported.

## Development

```console
cd rust
cargo test
cargo clippy --workspace --all-targets
```

The tests need no API key: a local server plays the model. One of them attaches
the Python client, if `python3` is 3.12 or newer. [DECISIONS.md](DECISIONS.md)
has the reasons behind the design.
