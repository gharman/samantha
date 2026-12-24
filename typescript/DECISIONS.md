# Decisions of the TypeScript port

The Python package is the reference for behavior. This file says where the Node
port had to differ, and why.

## She lives on a worker thread, with an agent on the main thread

In Python a resident thread shares all objects with the program. In Node a worker
thread shares none, and work on the main thread delays the program. So Samantha is
split. Everything that can wait (model calls, chat, journal, metrics, planning)
runs on a worker. A small agent (`src/agent.ts`) on the main thread holds the live
references, runs the fixed operations, and keeps the undo list. They talk through a
`MessagePort`.

The port delivers messages only when the event loop turns. For a program in a long
synchronous stretch, the worker rings through the V8 inspector, which can interrupt
running JavaScript. The agent then looks at its port at that point. A request that
the main thread does not start within 30 s is cancelled, so it can never run later
as a surprise.

## The V8 inspector shows what JavaScript hides

Module variables and running frames are invisible to other modules. There were three
ways to reach them:

- Ask the author to export or register everything. That is instrumentation, which
  Samantha is meant to make unnecessary.
- Rewrite each module as it loads. That needs a loader hook before the first import
  (a flag or a wrapper command), breaks line numbers, and changes the program that
  she is supposed to observe.
- Read them with the inspector. `inspector.Session.connectToMainThread()` works from
  a worker with no flag and no open port.

The port uses the third. The debugger is enabled for a few milliseconds during a
survey or an assignment, and disabled at once. If the worker dies while the main
thread is paused, V8 resumes it (tested by hand: exit, and an uncaught error).

## How a module variable is assigned

Only code inside a module can assign its `let`. The probe (`src/probe.ts`) pauses at
a moment when code of that module is on the stack, assigns in that frame, reads the
variable again, and resumes. The value waits in the agent under a token, so live
objects and functions can be assigned too.

Three facts about V8 shaped the code:

- A pause request on an idle program lands in Node's timer code. The probe steps from
  there into the project's callback.
- A pause request that lands in Node's own code while the program runs is dropped
  without a word, so the probe asks again.
- A variable of optimized code can be in a register, where the assignment does not
  reach it. After one step in that function V8 runs it unoptimized, and the
  assignment holds. The second read decides whether a change is reported as verified.

Before the last two were handled, about 1 in 40 assignments in a hot loop failed,
and was reported as failed. Afterwards 391 of 391 held under load.

A `const` stays a constant. V8 may have compiled its value into the code, and a
program that says `const` has said what it wants.

## Differences from Python

- `expose()` takes an object and a key, or a pair of functions. TypeScript checks the
  key and its type.
- Messages for the host's UI come through `onMessage()`. Node has no shared logging
  module to attach a handler to.
- A set must keep the type of a primitive value. Python programs often accept an
  integer for a float, but a string in a numeric variable is never what a typed
  program expects.
- A failed revert says what is left, and can be tried again.
- Calls run on the main thread, where all objects live. So there is no counterpart of
  Python's calls on an owning thread.
- The metric pattern needs a word boundary after `inf` and `nan`. Without it
  `level: info` reads as infinity and `user: nancy` as NaN, and each of them wakes the
  model.
- `tsx`, `tsc`, and Node's type stripping keep names, so paths use the names of the
  source. With a source map, she reads the original file.

## No dependencies

The model client is about 100 lines on `node:https`. Node's `fetch` gives up when the
response headers take longer than 300 s, which a long planning call can reach. The
source outline uses patterns and not the TypeScript compiler, because the model also
gets the source text.

## Not ported

The aliens demo needs a game library and a window, and has no counterpart here. The
training demo tells the same story with a printed table and no plot.
