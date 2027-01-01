# Security policy

heifer decodes untrusted files, so security issues are taken seriously.

## Supported versions

Security fixes are released for the latest published version, and backported to the previous
minor series (e.g. 0.4.x while 0.5 is current) for six months after a new minor release.

## Reporting a vulnerability

Please **do not open a public issue** for a vulnerability.
Report it privately through GitHub instead: go to the
[Security tab](https://github.com/memsafe-codecs/Heifer/security) and click **Report a vulnerability**.
If you cannot use GitHub, write to HarpeLm@proton.me.

Please include:

- the file that triggers the problem, or a way to produce it;
- the heifer version, and your platform;
- what happens (crash, hang, excessive memory use, wrong output).

You should get a reply within a week. Once a fix is released, the issue will be disclosed in a
GitHub security advisory and credited to you, unless you prefer otherwise.

## Scope

In scope:

- panics, infinite loops, excessive memory or CPU use on a crafted file, despite `Options::max_pixels`;
  what "excessive" means is set by these limits:
  - each decoded image is at most `max_pixels` (default 2^28, about 2 GiB of 16-bit RGBA);
  - a derived image (grid, overlay, `iden`) decodes at most 3 × `max_pixels` across its inputs,
    visits at most 131,072 of them, and reads at most twice the file size (or 64 MiB) of coded
    data. Its alpha plane and its gain map each have the same limits;
  - `decode_all` holds at most 3 × `max_pixels` of images and one more, and decodes at most 6 ×;
  - an AV1 image codes at most 4 times its size, over all its layers;
  - a view of a `Viewer` decodes at most 3 × 2^28 pixels, and each of its parts has the limits above;
  - the layers of a video picture (alpha plane, other views) are at most 4 × `max_pixels` together;
  - an image sequence holds at most 4 × `max_pixels` of frames waiting for display, and an edit
    list makes it decode at most 65,536 frames more than it stores and shows;
  - the data of one item, read from a file or reader, is at most twice the file size.

  Lower `max_pixels` to bound memory for untrusted files.
- any memory-safety issue (heifer forbids `unsafe` code, so this would most likely be in a dependency or the compiler).

Out of scope: decoding mistakes on valid files with no security impact. Please report those as
normal [issues](https://github.com/memsafe-codecs/Heifer/issues).

## Maintainers

heifer is maintained by HarpeLm, the only owner of the crates on crates.io.
