#!/usr/bin/env python3
"""Read the rendered upload view and check it against the plan.

The progress view draws the total line first and then one row per planned
file, in plan order. It redraws with cursor movements, so the captured
stream is a sequence of frames, not lines. This reads those frames and
answers two questions a unit test cannot: what a user actually saw on the
terminal, and whether a row ever claimed a number the sender did not give.

    progress-rows.py LOG EXPECTED

EXPECTED is one `name size` pair per planned upload, in plan order. The
script exits 1 and names the first violation it finds.
"""

import re
import sys

LABELS = ("waiting", "sending", "uploading", "done")
# A row starts with its label, and every frame starts with the total line.
ROW = re.compile(r"(?<!\S)(waiting|sending|uploading|done)\s+")
FRAME = "total "
# A percentage, a bar, or a clock on a row that has no byte feedback.
BAR = re.compile(r"[%#=\-]")
CLOCK = re.compile(r"\b\d+:\d{2}(:\d{2})?\b")


def rows(text):
    """Every row in the stream, as (frame index, label, body)."""
    found = []
    for index, frame in enumerate(text.split(FRAME)):
        starts = list(ROW.finditer(frame))
        for position, match in enumerate(starts):
            end = (
                starts[position + 1].start()
                if position + 1 < len(starts)
                else len(frame)
            )
            body = re.split(r"[\r\n]", frame[match.end() : end])[0].rstrip()
            found.append((index, match.group(1), body))
    return found


def name_of(body):
    return body.split("  ")[0].rstrip()


def main():
    log_path, expected_path = sys.argv[1], sys.argv[2]
    with open(log_path, "rb") as handle:
        text = handle.read().decode("utf-8", "replace")

    expected = []
    with open(expected_path, encoding="utf-8") as handle:
        for line in handle:
            if line.strip():
                path, size = line.split()
                # The view shows the file name, not the remote path.
                expected.append((path.rsplit("/", 1)[-1], int(size)))
    names = [name for name, _ in expected]
    zero = names[0]

    seen = rows(text)
    if not seen:
        print("no row was drawn; the view never rendered")
        return 1

    # The first frame that holds every row is the one the user saw in full.
    full = [
        frame
        for frame in range(len(text.split(FRAME)))
        if [name_of(body) for index, _, body in seen if index == frame] == names
    ]
    if not full:
        last = {}
        for index, _, body in seen:
            last.setdefault(index, []).append(name_of(body))
        drawn = max(last.values(), key=len)
        print(f"no frame held all {len(names)} rows in plan order")
        print(f"  expected: {' '.join(names)}")
        print(f"  the fullest frame drew: {' '.join(drawn)}")
        return 1

    for index, label, body in seen:
        if label in ("waiting", "sending"):
            if BAR.search(body) or CLOCK.search(body):
                print(f"{label} row carries a number it was not given: {body!r}")
                return 1

    for frame in full:
        drawn = [name_of(body) for index, _, body in seen if index == frame]
        if len(drawn) != len(set(drawn)):
            print(f"a frame drew a row twice: {' '.join(drawn)}")
            return 1

    # The zero-byte file is the case that shipped wrong: it must announce
    # itself and its size, and never a bar, a percentage or a clock.
    sending = [(label, body) for _, label, body in seen if name_of(body) == zero]
    if not any(
        label == "sending" and body == f"{zero}  0 B" for label, body in sending
    ):
        shown = ", ".join(f"{label} {body!r}" for label, body in sending) or "nothing"
        print(f"the zero-byte row never read 'sending {zero}  0 B': {shown}")
        return 1

    print(f"rows match the plan: {len(names)} rows, {len(full)} full frame(s)")
    print(f"zero-byte row: 'sending {zero}  0 B'")
    return 0


if __name__ == "__main__":
    sys.exit(main())
