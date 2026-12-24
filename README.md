# Samantha

Samantha lives inside your Python program. Add `import samantha`: she reads the
code, watches what it prints, notices when a goal is not met, and, if you let
her, changes the running program to meet it. No restart, no wrapper command.

https://github.com/user-attachments/assets/73e1d723-f010-4db4-83a6-97fa0350d9fe

![The aliens demo: Samantha's panel under the game](https://raw.githubusercontent.com/gharman/samantha/main/docs/img/aliens.png)

## Install

You need Python 3.12, 3.13, or 3.14 on macOS or Linux, and a model: an OpenAI API
key, an Anthropic API key, or a local model server (Ollama, LM Studio, vLLM).

```console
python -m pip install "samantha[demos]"
```

Do this in a virtual environment. `[demos]` adds the packages for the two demos
(pygame-ce, numpy, matplotlib); your own program needs `samantha` only. With
[uv](https://docs.astral.sh/uv/) you can run a demo with no install:
`uvx --from "samantha[demos]" samantha-demo aliens`.

Then set one of these, in the environment or in a file with the name `.env` in the
folder where you run the command:

- OpenAI: `OPENAI_API_KEY=sk-...`
- Anthropic: `ANTHROPIC_API_KEY=sk-ant-...`
- A local model: `SAMANTHA_PROVIDER=local` and `SAMANTHA_MODEL=<name>`, for Ollama a
  name from `ollama list`. For another server, set `SAMANTHA_BASE_URL` too.
  [Read this first](https://github.com/gharman/samantha/blob/main/docs/GUIDE.md#model-providers): small models do not work well.

A variable in the environment (`export OPENAI_API_KEY=sk-...`) wins over `.env`. If
both keys are set, choose one with `SAMANTHA_PROVIDER=openai` or
`SAMANTHA_PROVIDER=anthropic`.

The demos use pygame-ce (LGPL-2.1), installed separately with the `demos` extra.

## Demo 1: Samantha helps you win a game

```console
samantha-demo aliens
```

pygame's alien shooter. Samantha reads the game and plans her first move (about
20 s). Then press P to play: arrows move, Space fires, Esc quits. Her messages
show under the game and in the terminal. When you get hit the first time, she
makes the game easier at once: look for the green line "Samantha changed ...",
less than 1 s after the hit. Her aim is a fun game, not a game with no hits:
if you get hit more than twice in a minute, she makes it easier again; if you
go 30 s without a hit, she makes it a notch harder, but never harder than at
the start.

## Demo 2: Samantha fixes a training run

```console
samantha-demo training
```

A small training run with a live plot. One region of the data never trains,
but the total loss looks fine. At about round 30 Samantha notices it. Then she
raises that region's sampling weight in the running process, the plot marks
her change, and the red curve goes up. Close the plot window to stop.

![The training demo: Samantha's change marked on the plot](https://raw.githubusercontent.com/gharman/samantha/main/docs/img/training.png)

## Talk to Samantha (optional)

You do not need a second window. To talk to her, open a second terminal, activate
the same virtual environment, run `samantha`, and type, for example, `help` or
`slow the aliens down`. To make her wait for you instead of acting by herself:
`samantha-demo aliens --wait`.

## Use Samantha in your own program

In your program's venv, run `python -m pip install samantha`. Then:

```python
import samantha  # Samantha starts here

# daemon: goal: every region reaches fidelity 0.95
# daemon: sampling_weights are fair game within 0.1-5.0

print(f"fidelity: {fidelity:.3f} (target 0.95)")  # a metric with a target
```

That is all the instrumentation she needs. She finds what to change herself,
by introspection of the running program: modules, frames, globals, objects.
The `# daemon:` comments tell her what is allowed and what to leave alone. The
code enforces two forms, `<name> ... within A-B` and `<name> ... hands off`; the
others are instructions to the model, and in act mode the startup lines list
which is which. To give her a declared knob with bounds, add
`samantha.expose("rare_weight", obj=weights, attr="rare", bounds=(0.1, 5.0))`.
The code checks the bounds when she changes the knob through `exposed:rare_weight`;
a write to `weights.rare` through another path is not checked.

Put `OPENAI_API_KEY` or `ANTHROPIC_API_KEY` in a `.env` in your project folder, or
in the environment.
Samantha sends your project's source, its output, and live values to the
model API. By default Samantha only gives advice. `SAMANTHA=act` lets her
change the program, and `SAMANTHA_AUTONOMY=goal` lets her do it without being
asked. In act mode she can set any attribute and call any function that she
can reach in the live program, not only the declared knobs. Type `revert all`
in the chat to undo all her changes. `SAMANTHA=hack` goes one step further: she can
[replace a function](https://github.com/gharman/samantha/blob/main/docs/GUIDE.md#hack-mode-she-rewrites-a-function)
of your program with code that the model writes, while it runs. That code has all
the rights of your program, so try it on the demo first:
`samantha-demo training --hack`. Read
[what she can change, and the limits](https://github.com/gharman/samantha/blob/main/docs/GUIDE.md#what-samantha-can-change-and-the-limits)
before you use act mode on a program that matters. The
[guide](https://github.com/gharman/samantha/blob/main/docs/GUIDE.md) has the details: settings, chat, limits, and the demos.

## Start her in a program that is already running

With Python 3.14 or newer you do not need the import. When a run has gone badly for
six hours, put her in now:

```console
SAMANTHA=act samantha attach 1234 --log train.log
```

`1234` is the process ID, and `--log` gives her the output from before she came.
`samantha detach 1234` takes her out again, and the program keeps running. macOS and
Ubuntu need `sudo` for this. The
[guide](https://github.com/gharman/samantha/blob/main/docs/GUIDE.md#start-her-in-a-running-program)
has the requirements.

## If the install fails

- pip tries to build `pygame` (`SDL.h` not found): the venv is not active, or it
  is an old one (`python -m pip --version` must show your venv's folder). Make a
  new venv, then do the install again. The demos use `pygame-ce`,
  which has wheels for Python 3.12-3.14.
- Debian or Ubuntu: if `python3 -m venv` fails, `sudo apt install python3-venv`.

## Development

```console
git clone https://github.com/gharman/samantha.git
cd samantha
python3 -m venv .venv
source .venv/bin/activate
python -m pip install -e ".[demos,dev]"
cp .env.example .env        # then edit .env
python demo.py aliens       # or training: the demos in examples/, in place
python -m pytest
```

The guide has more about [the tests](https://github.com/gharman/samantha/blob/main/docs/GUIDE.md#development-and-tests), and
[RELEASING.md](https://github.com/gharman/samantha/blob/main/docs/RELEASING.md) tells how a version gets to PyPI.
