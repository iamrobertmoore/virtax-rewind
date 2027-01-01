const abi = @import("abi.zig");
const kernel = @import("kernel.zig");
const freeze = @import("freeze.zig");
const names = @import("names.zig");
const Chain = @import("Chain.zig");
const Layer = @import("Layer.zig");
const Memory = @import("Memory.zig");
const Region = @import("Region.zig");
const revert = @import("revert.zig");

const E = kernel.E;

/// A region made to stand on other layers. What it reads changes only at the
/// pages of the layers that are not under both what it was and what it is:
/// its own, which is given up, and those of either branch above the layer
/// where they part. Each of those is unmapped; every other page stays as it
/// is mapped. Or the own layer is kept, under a new name, and what the new
/// layers have is copied over its pages where they are mapped: the machine
/// writes most of the same ones again.
const Rebasing = struct {
    region: *Region,
    /// The layers whose pages may differ, each held.
    differing: [2 * abi.most_layers]*Layer,
    count: u32,
    stretch: u64,
    taken: u64,
    /// The own layer, where it is kept.
    kept: ?*Layer,
    dropped: u64,
    copied: u64,
    overtaken: bool,

    /// Puts the new chain in place, under the module's lock. Nothing is
    /// changed when it fails, or says a failure in `argument`.
    fn install(rebasing: *Rebasing, memory: *const Memory, argument: *abi.Rebase) c_int {
        const region = ofOwn(memory, &argument.own) orelse return refuse(argument, .no_such_layer, &argument.own);
        if (region.isWritten()) return -E.BUSY;
        if (Layer.find(&argument.new) != null) return refuse(argument, .layer_exists, &argument.new);
        const chain = kernel.heap.make(Chain) orelse return -E.NOMEM;
        const answer = under(chain, argument);
        if (answer != 0 or argument.failure != .none) {
            kernel.heap.free(chain);
            return answer;
        }
        const old = region.chain;
        var common: u32 = 0;
        while (common < old.depth - 1 and common < chain.depth and old.layers[common] == chain.layers[common]) common += 1;
        // A layer read from a file does not know which pages it has until
        // each is asked for.
        for (old.layers[common..old.depth]) |layer| if (layer.origin == .file) return invalid(chain);
        for (chain.layers[common..chain.depth]) |layer| if (layer.origin == .file) return invalid(chain);
        const keeps = argument.mode == abi.revert_copy;
        const own = if (keeps) old.top() else Layer.create(argument.new, .own, .kept, region.pages) orelse {
            kernel.heap.free(chain);
            return -E.NOMEM;
        };
        rebasing.kept = if (keeps) own else null;
        rebasing.region = region;
        for (old.layers[common..old.depth]) |layer| rebasing.differs(layer);
        for (chain.layers[common..chain.depth]) |layer| rebasing.differs(layer);
        chain.layers[chain.depth] = own;
        chain.depth += 1;
        for (chain.layers[0..chain.depth]) |layer| {
            layer.under += 1;
            layer.hold();
        }
        own.name = argument.new;
        // As at a freeze: a page of the layer given up may be mapped, and a
        // write on the new chain takes it away before it maps its own.
        @atomicStore(u32, &region.freezing, 1, .monotonic);
        kernel.fullBarrier();
        region.markAllMappedBelow();
        @atomicStore(*Chain, &region.chain, chain, .release);
        // A fault on the chain that was may still map a page of it, or put
        // one into the layer given up: it has by the time the pages are
        // looked for.
        freeze.waitForFaults(region);
        @atomicStore(u32, &region.freezing, 0, .release);
        for (old.layers[0..old.depth]) |layer| {
            layer.under -= 1;
            layer.putLater();
        }
        if (!keeps) old.top().unlistLater();
        freeze.retire(old);
        return 0;
    }

    fn differs(rebasing: *Rebasing, layer: *Layer) void {
        layer.hold();
        rebasing.differing[rebasing.count] = layer;
        rebasing.count += 1;
    }

    /// Unmaps every page that may differ, or copies over it, with the
    /// module's lock not held: each layer that differs is held, and none is
    /// written any more, but for a kept one by whoever the caller let write.
    fn settle(rebasing: *Rebasing) void {
        var pages: u64 = 0;
        for (rebasing.differing[0..rebasing.count]) |layer| {
            var here: u64 = 0;
            var away: u64 = 0;
            kernel.store.counts(layer.store, &here, &away);
            pages += here + away;
        }
        const parts: u32 = @intCast(@max(1, @min(most_parts, pages / pages_a_part)));
        rebasing.stretch = if (parts == 1) rebasing.region.words else @max(1, rebasing.region.words / (parts * stretches_a_part));
        if (parts == 1) part(rebasing, 0, 1) else kernel.parallel.run(&part, rebasing, parts);
    }

    fn part(context: *anyopaque, _: u32, _: u32) callconv(.c) void {
        const rebasing: *Rebasing = @ptrCast(@alignCast(context));
        var told = revert.Counts{};
        while (!@atomicLoad(bool, &rebasing.overtaken, .monotonic)) {
            const first = @atomicRmw(u64, &rebasing.taken, .Add, 1, .monotonic) * rebasing.stretch;
            if (first >= rebasing.region.words) break;
            if (!rebasing.through(first, @min(first + rebasing.stretch, rebasing.region.words), &told))
                @atomicStore(bool, &rebasing.overtaken, true, .monotonic);
        }
        _ = @atomicRmw(u64, &rebasing.dropped, .Add, told.dropped, .monotonic);
        _ = @atomicRmw(u64, &rebasing.copied, .Add, told.copied, .monotonic);
    }

    /// The groups of 64 pages from `first` to `end`. False when the own layer
    /// is kept and a freeze came first: what it has is a point's now.
    fn through(rebasing: *const Rebasing, first: u64, end: u64, told: *revert.Counts) bool {
        var word = first;
        while (rebasing.next(word, end)) |found| : (word = found + 1) {
            if (!rebasing.group(found, told)) return false;
            kernel.hooks.holdReverted();
            kernel.page.resched();
        }
        return true;
    }

    fn group(rebasing: *const Rebasing, word: u64, told: *revert.Counts) bool {
        const region = rebasing.region;
        var pages = rebasing.pagesOf(word);
        const bucket = Region.bucketOfWord(word);
        kernel.lock.holdBucket(region.table, bucket);
        defer kernel.lock.releaseBucket(region.table, bucket);
        if (rebasing.kept) |own| {
            const chain = @atomicLoad(*Chain, &region.chain, .acquire);
            if (chain.top() != own or own.is != .own) return false;
            pages &= ~rebasing.copyOver(chain, own, word, pages, told);
        }
        var left = pages;
        while (left != 0) {
            const from: u6 = @intCast(@ctz(left));
            const run: u64 = @ctz(~(left >> from));
            region.zap(word * 64 + from, run);
            told.dropped += run;
            if (from + run == 64) break;
            left &= ~@as(u64, 0) << @intCast(from + run);
        }
        region.markGone(word, pages);
        return true;
    }

    /// Makes the pages the kept own layer has in a group what the layers
    /// below it have now, and says which: any other it had it gives up, to be
    /// unmapped. Called with the group's bucket held.
    fn copyOver(rebasing: *const Rebasing, chain: *const Chain, own: *Layer, word: u64, pages: u64, told: *revert.Counts) u64 {
        var copied: u64 = 0;
        var left = pages;
        while (left != 0) : (left &= left - 1) {
            const at: u6 = @intCast(@ctz(left));
            const index = word * 64 + at;
            if (revert.copiedBack(rebasing.region, chain, index)) {
                copied |= @as(u64, 1) << at;
                told.copied += 1;
            } else if (kernel.store.take(own.store, index)) |taken| kernel.page.put(taken);
        }
        return copied;
    }

    /// The first group from `word` to `end` that a differing layer has a
    /// page of.
    fn next(rebasing: *const Rebasing, word: u64, end: u64) ?u64 {
        var nearest: ?u64 = null;
        for (rebasing.differing[0..rebasing.count]) |layer| {
            var index = word * 64;
            if (!kernel.store.next(layer.store, &index)) continue;
            if (index / 64 < (nearest orelse end)) nearest = index / 64;
        }
        return nearest;
    }

    /// The pages of a group that any differing layer has. A layer may be
    /// larger than the region: what lies past its end is none of its pages.
    fn pagesOf(rebasing: *const Rebasing, word: u64) u64 {
        const end = @min(rebasing.region.pages, word * 64 + 64);
        var pages: u64 = 0;
        for (rebasing.differing[0..rebasing.count]) |layer| {
            var index = word * 64;
            while (kernel.store.next(layer.store, &index) and index < end) : (index += 1)
                pages |= @as(u64, 1) << @intCast(index % 64);
        }
        return pages;
    }
};

/// Fewer pages than this for each part are not worth waking another
/// processor for.
const pages_a_part = 512;
const most_parts = 8;
const stretches_a_part = 16;

fn invalid(chain: *Chain) c_int {
    kernel.heap.free(chain);
    return -E.INVAL;
}

fn refuse(argument: *abi.Rebase, failure: abi.Failure, missing: *const abi.Name) c_int {
    argument.missing = missing.*;
    argument.failure = failure;
    return 0;
}

fn ofOwn(memory: *const Memory, own: *const abi.Name) ?*Region {
    var region = memory.regions;
    while (region) |mapped| : (region = mapped.sibling) {
        if (names.same(&mapped.chain.top().name, own)) return mapped;
    }
    return null;
}

/// The layers named to be under the region, found and fit to be, from the
/// lowest up.
fn under(chain: *Chain, argument: *abi.Rebase) c_int {
    chain.depth = 0;
    for (argument.over[0..argument.depth]) |*name| {
        const layer = Layer.find(name) orelse return refuse(argument, .no_such_layer, name);
        if (layer.is == .own) return -E.INVAL;
        if (!layer.isWhole()) return refuse(argument, .layer_incomplete, name);
        chain.layers[chain.depth] = layer;
        chain.depth += 1;
    }
    return 0;
}

/// Gives the region of the memory whose own layer is `own` the layers named
/// to stand on, and a new layer of its own, empty, in place of the one it
/// had: it then reads as a region just made over those layers, and is the
/// same region, mapped where it was. It costs by the pages of the layers that
/// differ, and a little by the memory's size: one bit a page is gone through
/// to mark what may be mapped. To copy, it keeps the own layer under
/// the new name, with pages that read as those layers do; `frozen_since` when
/// a freeze came before it was through them.
///
/// The caller has stopped whatever writes the memory, as for a revert: what
/// is written while this runs is in the layer given up or in the new one.
export fn virtax_rebase(memory: *Memory, argument: *abi.Rebase) callconv(.c) c_int {
    argument.failure = .none;
    argument.dropped = 0;
    argument.copied = 0;
    if (argument.depth >= abi.most_layers) return -E.NOSPC;
    if (!names.isValid(&argument.own) or !names.isValid(&argument.new)) return -E.INVAL;
    const rebasing = kernel.heap.make(Rebasing) orelse return -E.NOMEM;
    defer kernel.heap.free(rebasing);
    rebasing.count = 0;
    rebasing.taken = 0;
    rebasing.dropped = 0;
    rebasing.copied = 0;
    rebasing.overtaken = false;
    kernel.lock.hold();
    const answer = rebasing.install(memory, argument);
    const gone = Layer.takeGone();
    kernel.lock.release();
    Layer.freeGone(gone);
    if (answer != 0 or argument.failure != .none) return answer;
    rebasing.settle();
    argument.dropped = rebasing.dropped;
    argument.copied = rebasing.copied;
    if (rebasing.overtaken) argument.failure = .frozen_since;
    for (rebasing.differing[0..rebasing.count]) |layer| layer.put();
    return 0;
}
