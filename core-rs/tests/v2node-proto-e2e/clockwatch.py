import sys, time
# Reports wall-clock jumps relative to the monotonic clock (WSL resyncs its clock).
dur = float(sys.argv[1]) if len(sys.argv) > 1 else 60
base = time.time() - time.monotonic()
end = time.monotonic() + dur
jumps = []
while time.monotonic() < end:
    time.sleep(0.2)
    off = time.time() - time.monotonic()
    if abs(off - base) > 0.05:
        jumps.append((round(time.monotonic(), 1), round(off - base, 3)))
        base = off
print('wall-clock jumps (monotonic t, jump s):', jumps)
