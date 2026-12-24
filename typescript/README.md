# Samantha for TypeScript and Node

Samantha lives inside your Node program. Add `import "samantha"`: she reads the
code, watches what it prints, notices when a goal is not met, and, if you let
her, changes the running program to meet it. No restart, no wrapper command, no
flag for `node`.

This is the same resident as the [Python package](../README.md), written for
JavaScript and TypeScript programs. Settings, memory, journal, and chat are the
same, and either `samantha` command can attach to either kind of program.

## Install

You need Node 22.18 or later on macOS or Linux, and an OpenAI API key.

```console
git clone https://github.com/gharman/samantha.git
cd samantha/typescript
npm install
cp ../.env.example .env
```

Open `.env` and put your key after `OPENAI_API_KEY=`. An environment variable
also works, and it wins over `.env`. The package has no dependencies of its own
at run time.

## Demo: Samantha fixes a training run

```console
npm run demo
```

A small neural network trains in plain TypeScript. One region of the data never
gets a training point, but the total loss looks fine. After about 25 rounds
Samantha notices that `fidelity/rare` stays near 0.55 with a target of 0.95. She
raises that region's sampling weight in the running process, the program prints
the change, and the number goes up over the next 20 rounds. Ctrl-C stops the run.

`npm run demo -- --wait` makes her wait for you. Then run `npx samantha` in a
second terminal in this folder and type, for example, `help`. The aliens demo
exists only in Python.

## Use Samantha in your own program

In your project's folder, run `npm install /path/to/samantha/typescript`. Then:

```typescript
import * as samantha from "samantha"; // Samantha starts here

// daemon: goal: every region reaches fidelity 0.95
// daemon: samplingWeights are fair game within 0.1 to 5.0

console.log(`fidelity: ${fidelity.toFixed(3)} (target 0.95)`); // a metric with a target
```

The import must run on the main thread, near the top of the entry file. ES
modules and CommonJS both work, and so do TypeScript through Node's own type
stripping, `tsx`, and compiled output. With source maps, she reads the
TypeScript source and not the compiled file.

The `// daemon:` comments tell her what is allowed and what to leave alone. They
are instructions to the model, and the code does not enforce them. Put
`OPENAI_API_KEY` in a `.env` in your project folder, or in the environment.
Samantha sends your project's source, its output, and live values to the model
API.

By default she only gives advice. `SAMANTHA=act` lets her change the program, and
`SAMANTHA_AUTONOMY=goal` lets her do it without being asked:

```console
SAMANTHA=act SAMANTHA_AUTONOMY=goal node src/main.ts
```

Read [what she can change](#what-samantha-can-change) before you use act mode on a
program that matters.

### The functions

Only the import is necessary. These add precision:

```typescript
// A knob with hard bounds: a property of an object, or a variable with functions.
samantha.expose("learning_rate", config, "lr", { bounds: [1e-5, 0.1] });
samantha.expose("speed", {
  get: () => speed,
  set: (value: number) => { speed = value; },
  bounds: [1, 9],
});

samantha.goal("every region reaches fidelity 0.95");
samantha.event("switched to the second data set"); // a note in her journal
samantha.silence(10); // no wakes for 10 minutes; the chat still works

// Show her messages in your own UI. kind is flag, question, proposal, acted, info, or warning.
const stop = samantha.onMessage(({ kind, text }) => statusBar.show(kind, text));
```

The program must read a knob again when it uses it, for example at each round or
each request. A value that was copied at startup does not change.

### Settings, modes, and chat

All `SAMANTHA_*` settings have the names, defaults, and meanings of the
[settings table](../docs/GUIDE.md#settings-env-and-the-environment) in the Python
guide. That guide also explains the [modes](../docs/GUIDE.md#modes-and-autonomy),
[miss lines and slack lines](../docs/GUIDE.md#miss-lines), the
[chat](../docs/GUIDE.md#talk-to-samantha), and the
[journal](../docs/GUIDE.md#memory-and-the-journal). Three things are different
here:

- The project root is the nearest folder with `package.json` or `.git`.
- `SAMANTHA_ARM_CHILDREN=1` is about `node:cluster` workers, which run your main
  script again. A program that you start with `child_process` is a program of its
  own, and it gets a resident if it imports one. Worker threads never do.
- Regular expressions in `SAMANTHA_AUTONOMY_TRIGGER` and `SAMANTHA_AUTONOMY_SLACK`
  are JavaScript's.

## What Samantha can change

In act mode she builds a map of the live program. JavaScript hides module
variables and running functions from other code, so she reads them with the V8
inspector, from her own thread. She opens no port and needs no `--inspect`. The map
has these paths:

| Path | What it is |
|---|---|
| `exposed:learning_rate` | a knob that you declared |
| `module:src/game.ts::odds` | a module variable, exported or not |
| `module:src/game.ts::Alien/speed` | a static property, or a method under `/prototype/` |
| `frame:src/game.ts:main:0::state/level` | what a local variable of a running function holds |
| `object:Alien:0/position` | an instance of one of your classes |

The model picks from fixed operations on these paths: `search`, `inspect`, `set`,
`append`, `enqueue`, `call`, `intercept` (change the arguments or the result of
future calls), `rewrite_output`, `emit`, and `revert`. Each change is read back,
written to the journal, and, except for calls, can be reverted.

Some variables are out of reach, and she says so in place of claiming a change:

- A `const` or an imported name cannot be assigned. A property of its value can.
  So `settings.gravity = 3` works on a `const settings`, and `const LIMIT = 100`
  stays as it is.
- A `let` or a function of a module can be assigned only while code of that module
  runs. She waits up to 5 s for such a moment. If nothing calls the module any
  more, the change fails with that reason. Declare such a variable with `expose()`
  and a `set` function if you want her to reach it.
- Locals of functions are read-only, but the objects that they hold are not.
- A value keeps its type: a string in a numeric variable is refused.

What the code enforces is the same as in Python. The model cannot send code to
run. She refuses to call `eval`, `Function`, everything in `vm` and `child_process`,
the module loaders, `Worker`, `cluster.fork`, and `process.dlopen`. A knob refuses a
value outside its bounds on the `exposed:` path. Paths with a segment `eval`, `seed`,
`test`, `tests`, `ckpt`, or `checkpoint` cannot be changed.

Everything else is open in act mode. A call can run any other function that the map
reaches, for example your own `deleteUser`, or `rm` if a module imports it from
`node:fs/promises`. A directive such as "hands off" is an instruction to the model
and no check in the code. Use act mode only where you accept that, and use bounds
for hard limits.

## What it costs your program

She thinks, talks, and waits for the model on a worker thread. Your main thread
does the work of passing each output line to her, and in act mode it stops for
short moments while she reads the map or assigns a variable. The longest stops in
one act turn, on a cloud machine with 4 cores:

| Live objects of your classes | Longest stop |
|---|---|
| 0 | 0.07 s |
| 100,000 | 0.2 s |
| 1,000,000 | 0.8 s |

The long ones are a heap scan, at most once per 20 s and only during an act turn.
Above 512 MB of heap she scans once. Between act turns, and in the other modes, the
main thread does not stop for her.

A long synchronous loop is no obstacle. She reaches the program in the middle of
it, so a training loop that never returns to the event loop can be changed too.

At exit the program waits up to 1 s for her last journal rows. If she cannot start,
the program runs on and one `[samantha] disabled: <error>` line goes to stderr.

## Development

```console
npm test             # builds, then runs all tests (about 30 s)
npm run typecheck    # also checks the tests and the example
```

The tests start real programs and a scripted model behind a local HTTP server.
They need no key and make no calls to OpenAI. One test attaches Python's client
to a Node program. It is skipped without Python 3.12. Design notes are in
[DECISIONS.md](DECISIONS.md).

## Platform notes

- Linux is tested. macOS should work and is not tested yet. Windows is not
  supported.
- Under a debugger (`--inspect`) she does not pause your program, so module
  variables are read-only for her and she sees no frames.
- Bundled code works, but the whole bundle is one module, and minified names tell
  the model little.
- Bun starts her, but its `console.log` goes past her, and she sees only the
  declared knobs. Use Node.
- A program that a signal ends, for example with Ctrl-C and no handler, leaves its
  socket file behind. The next `samantha` command removes it.
