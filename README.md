# gpu

One queue for a computer's NVIDIA GPUs, for people and coding agents that share them. Whoever needs
a GPU puts `gpu run` in front of the command. Each job gets a GPU to itself, first come first served.

```
gpu run --name train --mins 40 -- python train.py
gpu status
```

It runs on Windows and Linux with any GPU that `nvidia-smi` lists. There is no service to keep running:
a background process exists only while a job is unfinished.

## Set up a computer

1. Install the NVIDIA driver and [Rust](https://rustup.rs) 1.89 or later. On Linux, Rust also needs a C
   linker, for example from `sudo apt install gcc`.
2. Install the program:

   ```
   cargo install --git https://github.com/andrewtjin/gpu-queue
   ```

3. Register the GPUs while no work is on them:

   ```
   gpu setup
   ```

`gpu setup` finds every GPU and notes how much memory is normally in use on it, so that a desktop does
not make a GPU look busy. A GPU counts as free while other programs use up to about 2,000 MiB more than
that. Run it again after a change of cards, or to choose:

| Option | Effect |
|---|---|
| `--only 0,2` | Register only these GPUs, by their `nvidia-smi` number |
| `--max-used-mib M` | A GPU is free when less than M MiB are in use |
| `--nvidia-smi PATH` | Where `nvidia-smi` is, if it is not on `PATH` |

## Use

| Command | Effect |
|---|---|
| `gpu run --name NAME --mins N -- COMMAND` | Queue COMMAND, follow its output, exit with its exit code |
| `gpu run ... --gpus 2 -- COMMAND` | The same with two GPUs |
| `gpu status` | What is running, waiting and finished |
| `gpu wait ID` | Follow a job again |
| `gpu cancel ID` | Stop a job, or take it out of the queue |
| `gpu first ID` | Move a waiting job to the front |
| `gpu pause` | Freeze the running jobs where they are; they keep their GPU memory |
| `gpu pause --stop` | Stop the running jobs and free the memory; they start again on resume |
| `gpu resume` | Go on |

`gpu help` has the details. In short:

- A job goes on when the command that queued it is stopped, or its terminal is closed.
- Everything a job started ends with it, except work that it hands to a service, such as `docker run` or
  `systemd-run`; pausing does not reach that either.
- A job gets no input. In a loop over a list, add `< /dev/null` to `gpu run`; without it, it takes the list
  for the job's input and queues at most the last line.
- After a restart of the computer, an unfinished job starts again once you sign in. Your program should
  continue from its own checkpoint; `GPU_QUEUE_START` tells it which start this is.
- With several GPUs, a job sees only its own, through `CUDA_VISIBLE_DEVICES`. No job overtakes one that
  is waiting for more GPUs.
- A job that a restart or a crash interrupted 5 times is given up.
- The queue and the output of each job, `ID.log`, are in `%LOCALAPPDATA%\gpu-queue` on Windows and in
  `~/.local/state/gpu-queue` on Linux.

## Coding agents

Tell them to use it, for example in `CLAUDE.md` or `AGENTS.md`:

> Run anything that uses the GPU through `gpu run --name NAME --mins N -- COMMAND`. Ask before
> `gpu first`, `gpu pause` or `gpu resume`.

An agent can cancel only the jobs of its own session. To have Claude Code ask you before an agent moves
its job up or pauses the queue, and to hide the GPUs from commands that skip the queue, add this to
`~/.claude/settings.json`:

```json
{
  "env": { "CUDA_VISIBLE_DEVICES": "-1", "WSLENV": "CUDA_VISIBLE_DEVICES" },
  "permissions": {
    "ask": [
      "Bash(gpu first:*)", "Bash(gpu pause:*)", "Bash(gpu resume:*)",
      "PowerShell(gpu first:*)", "PowerShell(gpu pause:*)", "PowerShell(gpu resume:*)"
    ]
  }
}
```

`WSLENV` hides the GPUs from commands in WSL too. A few Linux programs, such as vllm, do not load with -1;
start those with `CUDA_VISIBLE_DEVICES=` (empty), which hides the GPUs as well. Jobs in the queue still see
them. All of this is a reminder and not a lock: a script can get around it.

## Limits

- **GPUs that do not report their memory use**, such as those that share the computer's memory: the
  queue knows only of its own jobs, not of other programs.
- **GPUs split with MIG** count as one GPU.
- **WSL:** install it in Windows and queue Linux commands with `gpu run ... -- wsl -e COMMAND`. A second
  queue inside WSL would not know of the first.
- **Several users** of one computer each have their own queue. A queue still waits while another user's
  program fills the GPU's memory.
- **Restarts on Linux** go through a systemd user unit. Without systemd, run `gpu status` after a restart.
  A job that a sign-in started again gets SIGTERM and up to 60 seconds to save when you sign out. It goes on
  at the next sign-in, and that does not count as an interruption. On a server, run `loginctl enable-linger`
  once: jobs then start with the computer and do not depend on who is signed in.
- **`umask` and `ulimit`** on Linux come from the command that started the background process, not from
  each `gpu run`. Set them inside COMMAND if they matter.
- **Git Bash** cannot open `/dev/stderr` or `/dev/stdout` by name in a job. Write `>&2` instead of
  `> /dev/stderr`. It also turns an argument that starts with a Linux path into a Windows path. Put
  `MSYS_NO_PATHCONV=1` in front, as in `MSYS_NO_PATHCONV=1 gpu run ... -- wsl -e /home/me/train.sh`.

## Work on it

`cargo test` runs the real program with a stand-in for `nvidia-smi`, so it needs no GPU and touches none.
It needs Python, and on Windows Git Bash; the WSL tests run where WSL has a distribution.
