# Security policy

heifer decodes untrusted files, so security issues are taken seriously.

## Supported versions

Security fixes are released for the latest published version, and backported to the previous
minor series (e.g. 0.4.x while 0.5 is current) for six months after a new minor release.

## Reporting a vulnerability

Please **do not open a public issue** for a vulnerability.
Report it privately through GitHub instead: go to the
[Security tab](https://github.com/HarpeLm/Heifer/security) and click **Report a vulnerability**.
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
  - one call decodes at most 4 × `max_pixels` across the inputs of a derived image (grid,
    overlay, `iden`), visits at most 131,072 of them, and holds at most 4 × `max_pixels`
    of image-sequence frames waiting for display;
  - item data read from a file or reader adds up to at most twice the file size.

  Lower `max_pixels` to bound memory for untrusted files.
- any memory-safety issue (heifer forbids `unsafe` code, so this would most likely be in a dependency or the compiler).

Out of scope: decoding mistakes on valid files with no security impact. Please report those as
normal [issues](https://github.com/HarpeLm/Heifer/issues).

## Maintainers

heifer is maintained by HarpeLm, the only owner of the crates on crates.io.
