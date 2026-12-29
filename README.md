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

To remove it again, let the jobs finish, run `cargo uninstall gpu` and delete the queue's folder:
`%LOCALAPPDATA%\gpu-queue` on Windows, `~/.local/state/gpu-queue` on Linux.

## Use

| Command | Effect |
|---|---|
| `gpu run --name NAME --mins N -- COMMAND` | Queue COMMAND, follow its output, exit with its exit code |
| `gpu run ... --gpus 2 -- COMMAND` | The same with two GPUs |
| `gpu run ... -- wsl -e COMMAND` | On Windows, the same for a Linux command in WSL |
| `gpu status` | What is running, waiting and finished |
| `gpu wait ID` | Follow a job from here on; it names the file with the output so far |
| `gpu cancel ID` | End a job at once, or take it out of the queue |
| `gpu first ID` | Move a waiting job to the front |
| `gpu pause` | Freeze the running jobs where they are; they keep their GPU memory |
| `gpu pause --stop` | End the running jobs at once and free the memory; they start again on resume |
| `gpu resume` | Go on |

`gpu help` has the details. In short:

- A job goes on when the command that queued it is stopped, or its terminal is closed.
- Everything a job started ends with it, except work that it hands to a service, such as `docker run` or
  `systemd-run`; pausing does not reach that either. On Windows, `gpu` finds a job's Linux processes by
  looking through every running WSL distribution as root.
- A job gets no input. In a loop over a list, add `< /dev/null` to `gpu run`; without it, it takes the list
  for the job's input and queues at most the last line.
- After a restart of the computer, an unfinished job starts again once you sign in. Your program should
  continue from its own checkpoint; `GPU_QUEUE_START` tells it which start this is. It gets the environment
  it was queued with, even if a token in it has expired since.
- On a Linux server, run `loginctl enable-linger` once: jobs then start with the computer and do not
  depend on who is signed in.
- With several GPUs, a job sees only its own, through `CUDA_VISIBLE_DEVICES`. No job overtakes one that
  is waiting for more GPUs.
- A job that a restart or a crash interrupted 5 times is given up.
- `gpu cancel` and `gpu pause --stop` give a job no signal that it could catch to save its work.
- The queue and the output of each job, `ID.log`, are in `%LOCALAPPDATA%\gpu-queue` on Windows and in
  `~/.local/state/gpu-queue` on Linux, or below `XDG_STATE_HOME` where that is set. The last 100 finished
  jobs are kept. Until a job has finished, its environment is there too, so that it
  can start again: encrypted for your account on Windows, and on Linux a plain file that only you and root
  can read. `GPU_QUEUE_DIR` moves the folder; it must be one that only you can write to, because whoever
  can write to it can add a job that runs as you.

## Coding agents

Tell them to use it, for example in `CLAUDE.md` or `AGENTS.md`:

> Run anything that uses the GPU through `gpu run --name NAME --mins N -- COMMAND`. Ask before
> `gpu first`, `gpu pause` or `gpu resume`.

A Claude Code session can cancel only the jobs that it queued itself; other agents are not told apart
from you. To have Claude Code ask you before an agent moves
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

`WSLENV` hides the GPUs from commands in WSL too; if you have a `WSLENV` already, add the name to it. A few
Linux programs, such as vllm, do not load with -1;
start those with `CUDA_VISIBLE_DEVICES=` (empty), which hides the GPUs as well. Jobs in the queue still see
them. All of this is a reminder and not a lock: a script can get around it.

## Limits

- A GPU split with MIG counts as one GPU.
- Each user of a computer has their own queue. A queue still waits while another user's program fills a
  GPU's memory.
- A Git Bash script cannot open `/dev/stderr` or `/dev/stdout` by name in a job. Write `>&2` instead of
  `> /dev/stderr`.

## Work on it

`cargo test` runs the real program with a stand-in for `nvidia-smi`, so it needs no GPU and touches none.
It needs Python, and on Windows Git Bash; the WSL tests run where WSL has a distribution.

Real jobs have run on one computer so far: Windows 11 with WSL 2 and a single GPU. Several GPUs and Linux
without WSL are covered by the tests only.

## License

[MIT](LICENSE)
