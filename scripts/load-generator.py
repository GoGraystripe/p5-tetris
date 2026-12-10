import argparse
import asyncio
import csv
import random
import sys
import time


async def stop_process(process):
    if process.returncode is None:
        try:
            process.terminate()
        except ProcessLookupError:
            pass
    await process.communicate()


async def register(client, username, limit):
    async with limit:
        process = await asyncio.create_subprocess_exec(
            *client, "register", "--username", username,
            stdout=asyncio.subprocess.PIPE,
        )
        try:
            output, _ = await asyncio.wait_for(process.communicate(), timeout=60)
        finally:
            await stop_process(process)

        # ERR just means an earlier run already registered this name
        if process.returncode and output.strip() != b"ERR":
            raise RuntimeError(f"registration failed for {username}")


async def play(client, username, layers, resources, counts):
    counts["queued"] += 1
    state = "queued"
    process = None

    try:
        process = await asyncio.create_subprocess_exec(
            *client, "matchmake",
            "--username", username,
            "--resources", resources,
            "--search-layers", str(layers),
            "--events",
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.DEVNULL,
        )

        if await process.stdout.readline() != b"GAME_START\n":
            counts["failed"] += 1
            return

        counts["queued"] -= 1
        counts["playing"] += 1
        state = "playing"

        output, _ = await process.communicate()
        if process.returncode == 0 and output.strip() in {b"WIN", b"LOSS", b"DRAW"}:
            counts["completed"] += 1
        else:
            counts["failed"] += 1
    except OSError:
        counts["failed"] += 1
    finally:
        counts[state] -= 1
        if process is not None:
            await stop_process(process)


async def bot_loop(client, username, layers, args, end, counts, seed):
    rng = random.Random(seed)
    await asyncio.sleep(rng.uniform(0, 5))

    while time.monotonic() < end:
        await play(client, username, layers, args.resources, counts)
        await asyncio.sleep(rng.expovariate(1.0 / args.mean_rest))


async def run(args):
    client = [args.client, "--server", args.server]
    usernames = [f"{args.prefix}-{index}" for index in range(args.n)]
    if any(len(name) > 32 or not name.isascii() for name in usernames):
        raise ValueError("choose a shorter ASCII username prefix")

    limit = asyncio.Semaphore(16)
    await asyncio.gather(*(register(client, name, limit) for name in usernames))
    print(f"registered {args.n} bots", file=sys.stderr)

    counts = dict(queued=0, playing=0, completed=0, failed=0)
    start = time.monotonic()
    end = start + args.seconds
    bots = [
        asyncio.create_task(
            bot_loop(client, name, (0, 2, 5)[index % 3], args, end, counts, args.seed + index)
        )
        for index, name in enumerate(usernames)
    ]

    writer = csv.writer(sys.stdout)
    writer.writerow(["elapsed_seconds", *counts])
    try:
        while time.monotonic() < end:
            writer.writerow([round(time.monotonic() - start, 3), *counts.values()])
            sys.stdout.flush()
            await asyncio.sleep(min(1.0, max(0.0, end - time.monotonic())))
    finally:
        # stop starting games at the deadline and let started games finish
        _, pending = await asyncio.wait(bots, timeout=args.drain_seconds)
        for bot in pending:
            bot.cancel()
        await asyncio.gather(*bots, return_exceptions=True)

    print(f"completed={counts['completed']} failed={counts['failed']}", file=sys.stderr)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("n", type=int)
    parser.add_argument("--server", required=True)
    parser.add_argument("--client", default="target/release/tetris-client")
    parser.add_argument("--resources", default="resources")
    parser.add_argument("--prefix", default="load")
    parser.add_argument("--seconds", type=float, default=1800)
    parser.add_argument("--drain-seconds", type=float, default=310)
    parser.add_argument("--mean-rest", type=float, default=1.0)
    parser.add_argument("--seed", type=int, default=1)

    args = parser.parse_args()

    if args.n < 1 or args.seconds <= 0 or args.mean_rest <= 0 or args.drain_seconds < 0:
        parser.error("use a positive bot count, duration, and mean rest, and a nonnegative drain time")

    asyncio.run(run(args))


if __name__ == "__main__":
    main()
