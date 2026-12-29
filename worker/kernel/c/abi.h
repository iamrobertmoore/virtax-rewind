#ifndef VIRTAX_ABI_H
#define VIRTAX_ABI_H

#include <linux/ioctl.h>
#include <linux/types.h>

#define VIRTAX_NAME_SIZE 64
#define VIRTAX_NO_SUCH_MEMORY 5
#define VIRTAX_KIND 'x'
/*
 * The number of this ABI: the ioctls and their structs, here, in abi.zig and
 * in src/abi.rs, which must all say the same. Whoever changes any of them
 * makes it one more in all three. The module will not load when abi.zig
 * says another, and programs refuse a module whose number they do not know.
 */
#define VIRTAX_ABI 4

struct virtax_open {
	char layer[VIRTAX_NAME_SIZE];
	u64 size;
	u32 failure;
	u32 reserved;
};

struct virtax_runs {
	u64 runs;
	u64 capacity;
	u64 count;
};

/*
 * mode VIRTAX_TAKE_OPEN takes the memory open: write() may go on laying into
 * its regions until the taker seals it (VIRTAX_MEMORY_SEAL), which a vmm
 * does before it first runs the machine. Any other take is sealed at once.
 */
#define VIRTAX_TAKE_OPEN 1

struct virtax_take {
	char memory[VIRTAX_NAME_SIZE];
	u64 size;
	u32 failure;
	u32 mode;
};

#define VIRTAX_MEMORY_TAKE _IOWR(VIRTAX_KIND, 1, struct virtax_take)
#define VIRTAX_MEMORY_SEAL _IO(VIRTAX_KIND, 3)

struct virtax_release {
	u64 first;
	u64 count;
	u64 released;
};

#define VIRTAX_MEMORY_RELEASE _IOWR(VIRTAX_KIND, 2, struct virtax_release)

/*
 * Puts the taken memory back to its latest freeze: the pages written since
 * are given back (VIRTAX_REVERT_DROP), or the pages below are copied over
 * them where they are mapped (VIRTAX_REVERT_COPY), so that writing them again
 * does not fault. `own` names the own layer the caller expects, whose region
 * alone is put back, or is empty for every region of the memory. The caller
 * has stopped whatever writes the memory.
 */
#define VIRTAX_REVERT_DROP 0
#define VIRTAX_REVERT_COPY 1

struct virtax_revert {
	char own[VIRTAX_NAME_SIZE];
	u64 dropped;
	u64 copied;
	u32 failure;
	u32 mode;
};

#define VIRTAX_MEMORY_REVERT _IOWR(VIRTAX_KIND, 4, struct virtax_revert)

/*
 * Gives the region of the taken memory whose own layer is `own` other layers
 * to stand on, the `depth` first of `over` from the lowest up, and an empty
 * own layer named `new_own`. It stays the same region, mapped where it was:
 * the pages of the layers that differ are unmapped, and counted in `dropped`.
 * With the mode VIRTAX_REVERT_COPY the own layer stays, under its new name:
 * its pages get what the new layers have, where they are mapped, and are
 * counted in `copied`. When it fails nothing is changed, and `missing` names
 * the layer it failed for; but for `frozen_since`, as at a revert. The caller
 * has stopped whatever writes the memory.
 */
#define VIRTAX_MOST_LAYERS 64

struct virtax_rebase {
	char own[VIRTAX_NAME_SIZE];
	char new_own[VIRTAX_NAME_SIZE];
	u32 depth;
	u32 failure;
	u64 dropped;
	u64 copied;
	u32 mode;
	u32 reserved;
	char missing[VIRTAX_NAME_SIZE];
	char over[VIRTAX_MOST_LAYERS][VIRTAX_NAME_SIZE];
};

#define VIRTAX_MEMORY_REBASE _IOWR(VIRTAX_KIND, 5, struct virtax_rebase)

#define VIRTAX_STORAGE_OUTGOING _IOWR(VIRTAX_KIND, 1, struct virtax_open)
#define VIRTAX_STORAGE_INCOMING _IOWR(VIRTAX_KIND, 2, struct virtax_open)
#define VIRTAX_STORAGE_PAGES _IOWR(VIRTAX_KIND, 3, struct virtax_runs)
#define VIRTAX_STORAGE_FINISH _IO(VIRTAX_KIND, 4)

#endif
