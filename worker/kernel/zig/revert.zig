const abi = @import("abi.zig");
const kernel = @import("kernel.zig");
const Away = @import("Away.zig");
const Chain = @import("Chain.zig");
const Layer = @import("Layer.zig");
const Memory = @import("Memory.zig");
const Region = @import("Region.zig");
const names = @import("names.zig");

/// What the layers below a region's own have at a page: the page, nothing
/// (it reads as zeros), or a page that is not in memory now.
const Below = union(enum) { page: *kernel.Page, nothing, elsewhere };

/// As a fault looks, from the top down, but bringing nothing into memory.
/// Called with the page's bucket held, which keeps the page found from being
/// put away meanwhile.
fn below(chain: *const Chain, index: u64) Below {
    var level = chain.depth - 1;
    while (level > 0) {
        level -= 1;
        const layer = chain.layers[level];
        if (index >= layer.pages) continue;
        var entry: u64 = 0;
        if (kernel.store.look(layer.store, index, &entry)) |page| return .{ .page = page };
        if (Away.slotOf(entry) != 0) return .elsewhere;
        if (layer.origin == .file and !kernel.store.isAbsent(layer.store, index)) return .elsewhere;
    }
    return .nothing;
}

/// Makes the own layer's page what the layers below have, where it is mapped,
/// so that the machine's next write to it faults no more. False where that
/// cannot be done at once, and the page is to be dropped: the own page is put
/// away or is the page of zeros every layer shares, or the page below is not
/// in memory.
pub fn copiedBack(region: *Region, chain: *const Chain, index: u64) bool {
    var entry: u64 = 0;
    const page = kernel.store.look(chain.top().store, index, &entry) orelse return false;
    const zeros = kernel.page.zero();
    if (page == zeros) return false;
    kernel.page.copy(page, switch (below(chain, index)) {
        .page => |original| original,
        .nothing => zeros,
        .elsewhere => return false,
    });
    region.markChanged(index);
    return true;
}

pub const Counts = struct { dropped: u64 = 0, copied: u64 = 0 };

/// Undoes what the own layer has from page `index` on, which it has, within
/// the page's group (one bucket's), under that bucket: each run of pages
/// dropped is unmapped once. Leaves `index` at the next page the own layer
/// has, or null once it has none. False when `own` is no longer the region's
/// own layer: a freeze came first, and what is left of it is a point's now.
fn revertGroup(region: *Region, own: *Layer, index: *?u64, copy: bool, told: *Counts) bool {
    var at = index.* orelse return true;
    const group = at / Away.run_pages;
    const bucket = Region.bucketOf(at);
    kernel.lock.holdBucket(region.table, bucket);
    defer kernel.lock.releaseBucket(region.table, bucket);
    const chain = @atomicLoad(*Chain, &region.chain, .acquire);
    // A freeze marks the layer shared before its new chain is in place, and
    // then waits for this bucket.
    if (chain.top() != own or own.is != .own) return false;
    var run_from: u64 = at;
    var run_length: u64 = 0;
    while (true) {
        if (copy and copiedBack(region, chain, at)) {
            told.copied += 1;
        } else {
            if (kernel.store.take(own.store, at)) |taken| kernel.page.put(taken);
            region.markReleased(at);
            if (run_length != 0 and at != run_from + run_length) {
                region.zap(run_from, run_length);
                run_length = 0;
            }
            if (run_length == 0) run_from = at;
            run_length += 1;
            told.dropped += 1;
        }
        at += 1;
        if (!kernel.store.next(own.store, &at)) {
            index.* = null;
            break;
        }
        index.* = at;
        if (at / Away.run_pages != group) break;
    }
    if (run_length != 0) region.zap(run_from, run_length);
    return true;
}

/// One region's revert, gone through in stretches: each part takes the next
/// stretch no part has taken, until there is none, so that pages written
/// close together are shared out as those written apart are.
const Reverting = struct {
    region: *Region,
    own: *Layer,
    copy: bool,
    stretch: u64,
    taken: u64 = 0,
    dropped: u64 = 0,
    copied: u64 = 0,
    overtaken: bool = false,

    fn part(context: *anyopaque, _: u32, _: u32) callconv(.c) void {
        const reverting: *Reverting = @ptrCast(@alignCast(context));
        var told = Counts{};
        while (!@atomicLoad(bool, &reverting.overtaken, .monotonic)) {
            const first = @atomicRmw(u64, &reverting.taken, .Add, 1, .monotonic) * reverting.stretch;
            if (first >= reverting.region.pages) break;
            if (!reverting.through(first, first + reverting.stretch, &told))
                @atomicStore(bool, &reverting.overtaken, true, .monotonic);
        }
        _ = @atomicRmw(u64, &reverting.dropped, .Add, told.dropped, .monotonic);
        _ = @atomicRmw(u64, &reverting.copied, .Add, told.copied, .monotonic);
    }

    /// The pages from `first` to `end`, whole groups. False when a freeze came first.
    fn through(reverting: *const Reverting, first: u64, end: u64, told: *Counts) bool {
        var at = first;
        var index: ?u64 = if (kernel.store.next(reverting.own.store, &at)) at else null;
        while (index) |next| {
            if (next >= end) return true;
            if (!revertGroup(reverting.region, reverting.own, &index, reverting.copy, told)) return false;
            kernel.hooks.holdReverted();
            kernel.page.resched();
        }
        return true;
    }
};

/// Fewer pages than this in the own layer for each part are not worth waking
/// another processor for.
const pages_a_part = 512;
const most_parts = 8;
const stretches_a_part = 16;

/// The own layer of the region, held: the caller puts it.
fn ownOf(region: *Region) *Layer {
    // Any bucket keeps the chain: a freeze and a merge wait for every one
    // before they free the chain that was.
    kernel.lock.holdBucket(region.table, 0);
    defer kernel.lock.releaseBucket(region.table, 0);
    const own = @atomicLoad(*Chain, &region.chain, .acquire).top();
    own.hold();
    return own;
}

/// Puts the memory's regions back to their latest freeze: walks only the
/// pages each region's own layer has, so that it costs by what was written
/// since, not by the memory's size. With a name, only the region whose own
/// layer has it, and `no_such_layer`, with nothing changed, when none does.
/// `frozen_since` when a freeze put a new layer over a region while this
/// went through it: the region is then neither at one point nor at the other.
///
/// The caller has stopped whatever writes the memory: a page written while
/// this runs is undone or kept, whichever came last.
export fn virtax_revert(memory: *Memory, argument: *abi.Revert) callconv(.c) void {
    const any = argument.own[0] == 0;
    const copy = argument.mode == abi.revert_copy;
    argument.dropped = 0;
    argument.copied = 0;
    argument.failure = if (any) .none else .no_such_layer;
    var region = @atomicLoad(?*Region, &memory.regions, .acquire);
    while (region) |mapped| : (region = @atomicLoad(?*Region, &mapped.sibling, .acquire)) {
        const own = ownOf(mapped);
        defer own.put();
        if (!any) {
            if (!names.same(&own.name, &argument.own)) continue;
            argument.failure = .none;
        }
        var held: u64 = 0;
        var away: u64 = 0;
        kernel.store.counts(own.store, &held, &away);
        const parts: u32 = @intCast(@max(1, @min(most_parts, (held + away) / pages_a_part)));
        const groups = (mapped.pages + Away.run_pages - 1) / Away.run_pages;
        var reverting = Reverting{
            .region = mapped,
            .own = own,
            .copy = copy,
            .stretch = Away.run_pages * if (parts == 1) groups else @max(1, groups / (parts * stretches_a_part)),
        };
        if (parts == 1) Reverting.part(&reverting, 0, 1) else kernel.parallel.run(&Reverting.part, &reverting, parts);
        argument.dropped += reverting.dropped;
        argument.copied += reverting.copied;
        if (reverting.overtaken) {
            argument.failure = .frozen_since;
            return;
        }
    }
}
