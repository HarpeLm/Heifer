"""limits.py PROGRAM PICTURES: peak memory of heifer under two limits."""
import runpy, sys

program, pictures = sys.argv[1], sys.argv[2]
sys.argv = ["measure.py", program, "nowhere"]
run = runpy.run_path("bench/measure.py")["run"]
idle = run("idle", pictures + "/small.avif")
for name in "128mp-10bit-444", "67mp-10bit-444", "67mp-10bit-444-turned", "48mp-turned":
    for mib, megapixels in (512, 0), (512, 64), (256, 0):
        out, peak, private = run("heifer", f"{pictures}/{name}.avif", 0, 1, mib, megapixels)
        print(f"LIMIT {name}\t{mib} MiB, {megapixels or 'any'} Mpx\t{out}\tpeak set {peak - idle[1]:.0f} MiB\tpeak private {private - idle[2]:.0f} MiB")
