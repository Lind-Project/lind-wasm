# LFI runtime

This runtime uses LFI core contexts to execute cages. Guest memory mappings are
managed by RawPOSIX and applied through the LFI runtime's memory hooks.
Core requests the sandbox reservation through `do_mmap` before `init_cage`
and initializes its vmmap from the reservation and guest address width.
LFI registers its existing guard regions through 3i `mmap` with `MAP_RUNTIME`
during `init_cage`; RawPOSIX records them as runtime-owned and guest mappings
cannot replace them. Core chooses the initial heap from the remaining free
address space.
The reservation is released by `terminate_cage`, including after a failed
image load.

## Limitations

### Fixed mapping replacement

LFI's fixed mapping replacement can discard the existing mapping before the
new mapping is successfully installed. LFI first removes the old mapping and
its metadata, then attempts the new host mapping and any required verification.
If that attempt fails, LFI removes the new metadata but does not restore the old
mapping or its contents. RawPOSIX would still record the old mapping because
the runtime reported an error.

For example, suppose a writable guest page contains data and a guest requests
`mmap` with `MAP_FIXED` over that page. If LFI removes the old page and the new
host mapping fails, the request returns an error, but the old data may already
be lost while RawPOSIX's vmmap still describes the old page.

The runtime permits fixed replacements, including the anonymous `PROT_NONE`
remaps used to release guest mappings. If a replacement fails, it reports an
error and logs a warning that the old mapping may have been lost. Preserving
the old mapping on failure requires a change to LFI's replacement behavior.
