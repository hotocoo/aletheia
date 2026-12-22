# ADR-303: Ctrl-C from a keyboard and from the desktop

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-CON-014 (new)
**Builds on:** ADR-293 (Ctrl-C ends a blocking run), ADR-083 (the terminal window), ADR-290 (the USB
keyboard under a live desktop).

## Context

ADR-293 proved Ctrl-C over serial only and did not give it to the desktop's terminal window. A
blocking run holds the console's thread with interrupts masked, and nothing but that thread's idle
work and the run loop could pump the desktop. The run loop did not. So for the whole of a `run` or
`together` the display and the pointer froze, virtio key events stayed in the device's queue, and
USB keys, which a live desktop takes, stopped in the terminal window's queue.

## Decision

* **The run loop pumps the desktop.** Each target's `interrupt_typed`, asked before every turn and
  every wait, pumps the live desktop. The display and the pointer move during a blocking run, and a
  program with its own window is shown and can be steered during one.
* **What was typed at the terminal window is offered to the console's ring.** The ring's one rule
  decides it (ADR-293): Ctrl-C belongs to the run, every other byte is kept in order for the editor.
* **The terminal window shows the running notice**, as the serial line does.
* **A full ring hears a decoded Ctrl-C too.** `push_seq`, which the PS/2 keyboard uses, refused it
  when the ring had no room.
* **`draw nap` only sleeps.** A gate needs a run that does not end by itself before the chord. It
  still ends after the run's sleep budget (60 seconds).

## Evidence

* Host: a full watched ring takes a Ctrl-C offered as a key sequence. Without the change the test
  fails.
* `scripts/vinput-e2e.sh` (x86-64, virtio), `scripts/desktop-e2e-dt.sh` (aarch64 and riscv64,
  virtio), `scripts/usbkbd-e2e.sh` (aarch64 and x86-64, USB, with and without the desktop) and
  `scripts/keyboard-e2e.sh` (x86-64, PS/2): `run draw nap` is typed on that keyboard, then Ctrl-C,
  and the program is reported as interrupted.

## What this is not

* **Not for a program's own window.** A program that opens a window takes the focus, and Ctrl-C
  typed there is that program's input. Click the terminal window first.
* **Typed ahead at the window is an interrupt.** A Ctrl-C still in the desktop's queues when a run
  starts ends the run, unlike one already in the console's ring.
* **The desktop is pumped only between turns and on waking.** It is not pumped inside one long
  kernel operation, such as a large namespace write.
* **That the display and the pointer move during a run is not photographed or read back.** The gates
  show only that virtio and USB keys reach the run, which needs the pump.
* **PS/2 is proved without a desktop.** With one, QEMU routes injected keys to the virtio keyboard.
