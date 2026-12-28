//! Random Redis commands from a seed, and the little of the protocol the
//! hunt needs.

/// A small generator (splitmix64): the same seed gives the same case on any
/// machine.
pub struct Draw(u64);

impl Draw {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    fn of<'a>(&mut self, some: &[&'a str]) -> &'a str {
        some[(self.next() % some.len() as u64) as usize]
    }
}

/// Commands by their shape: K is a key, V a value, N a number, and M one to
/// four pairs of a key and a value. No shape names a fault: they are what the
/// documentation of each command says.
const SHAPES: &[&str] = &[
    "SET K V",
    "SETNX K V",
    "SETRANGE K N V",
    "GETRANGE K N N",
    "GETDEL K",
    "APPEND K V",
    "INCRBY K N",
    "MSET M",
    "MSETNX M",
    "DEL K K",
    "RENAME K K",
    "COPY K K",
    "EXPIRE K N",
    "PERSIST K",
    "LPUSH K V V",
    "RPUSH K V",
    "LINSERT K BEFORE V V",
    "LREM K N V",
    "LTRIM K N N",
    "LRANGE K N N",
    "LMOVE K K LEFT RIGHT",
    "SADD K V V",
    "SREM K V",
    "SMOVE K K V",
    "SRANDMEMBER K N",
    "SINTERSTORE K K K",
    "SUNIONSTORE K K K",
    "HSET K V V",
    "HDEL K V",
    "HINCRBY K V N",
    "HGETALL K",
    "ZADD K N V N V",
    "ZINCRBY K N V",
    "ZREMRANGEBYRANK K N N",
    "ZRANGESTORE K K N N",
    "ZUNIONSTORE K N K K",
    "XADD K * V V",
    "XTRIM K MAXLEN N",
    "XRANGE K - +",
    "SETBIT K N 1",
    "BITOP AND K K K",
    "BITPOS K 1 N",
    "PFADD K V V",
    "PFMERGE K K K",
    "GEOADD K N N V",
    "OBJECT ENCODING K",
    "SORT K ALPHA",
    "TYPE K",
];

const KEYS: &[&str] = &[
    "str", "num", "list", "set", "hash", "zset", "stream", "new", "none",
];
const VALUES: &[&str] = &[
    "a",
    "b",
    "7",
    "-1",
    "3.5",
    "",
    "a-value-longer-than-an-embedded-one-would-be-held-in-place",
];
const NUMBERS: &[&str] = &["0", "1", "-1", "2", "3", "17", "100", "-100", "65536"];

/// What servers of today take besides, drawn from with `--wide`: a server
/// that does not know one says so and goes on.
const MORE: &[&str] = &[
    "BITFIELD K SET u8 N N INCRBY i5 N N",
    "BITFIELD K OVERFLOW SAT INCRBY i64 N N GET u63 N",
    "BITCOUNT K N N BIT",
    "BITOP DIFF K K K",
    "BITOP ONE K K K",
    "LCS K K IDX WITHMATCHLEN",
    "GETEX K PX N",
    "INCRBYFLOAT K V",
    "SET K V GET EX N",
    "LPOS K V RANK N COUNT N MAXLEN N",
    "LMPOP 2 K K LEFT COUNT N",
    "LSET K N V",
    "LPOP K N",
    "SINTERCARD 2 K K LIMIT N",
    "SDIFFSTORE K K K",
    "SPOP K N",
    "HRANDFIELD K N WITHVALUES",
    "HINCRBYFLOAT K V V",
    "HEXPIRE K N FIELDS 2 V V",
    "HPEXPIRE K N GT FIELDS 1 V",
    "HPERSIST K FIELDS 1 V",
    "HTTL K FIELDS 2 V V",
    "HGETDEL K FIELDS 2 V V",
    "HGETEX K PX N FIELDS 1 V",
    "HSETEX K FXX PX N FIELDS 1 V V",
    "ZADD K GT CH N V N V",
    "ZMPOP 2 K K MIN COUNT N",
    "ZPOPMAX K N",
    "ZRANDMEMBER K N WITHSCORES",
    "ZRANGE K N N REV LIMIT N N BYSCORE",
    "ZRANGEBYLEX K - + LIMIT N N",
    "ZINTERSTORE K 2 K K WEIGHTS N N AGGREGATE MAX",
    "ZDIFFSTORE K 2 K K",
    "ZREMRANGEBYSCORE K N N",
    "GEOSEARCHSTORE K K FROMLONLAT N N BYBOX N N km COUNT N",
    "GEORADIUS K N N N km STORE K",
    "XADD K N-N V V",
    "XADD K MAXLEN ~ N * V V",
    "XDEL K N-N",
    "XSETID K N-N ENTRIESADDED N MAXDELETEDID N-N",
    "XGROUP CREATE K V N MKSTREAM",
    "XGROUP SETID K V N ENTRIESREAD N",
    "XGROUP DESTROY K V",
    "XREADGROUP GROUP V V COUNT N STREAMS K >",
    "XREADGROUP GROUP V V COUNT N STREAMS K 0",
    "XAUTOCLAIM K V V N N COUNT N",
    "XCLAIM K V V N N-N FORCE JUSTID",
    "XPENDING K V IDLE N - + N",
    "XACK K V N-N",
    "XACKDEL K V DELREF IDS 1 N-N",
    "XDELEX K ACKED IDS 1 N-N",
    "XINFO STREAM K FULL COUNT N",
    "SORT K BY K* GET # LIMIT N N STORE K",
    "PFCOUNT K K",
    "PFDEBUG TODENSE K",
    "OBJECT FREQ K",
    "MEMORY USAGE K SAMPLES N",
    "MOVE K N",
    "SWAPDB 0 N",
    "RENAMENX K K",
    "EVAL redis.call('ZADD',KEYS[1],ARGV[1],ARGV[2]);return{redis.call('OBJECT','ENCODING',KEYS[1])} 1 K N V",
    "EVAL return(cjson.encode(cjson.decode(ARGV[1]))) 0 V",
    "EVAL return(cmsgpack.unpack(ARGV[1])) 0 V",
    "EVAL return(struct.unpack(ARGV[1],ARGV[2])) 0 V V",
    "CLIENT NO-EVICT ON",
    "CONFIG SET hash-max-listpack-entries N",
    "CONFIG SET list-max-listpack-size N",
    "CONFIG SET zset-max-listpack-entries N",
    "CONFIG SET set-max-listpack-entries N",
    "CONFIG SET stream-node-max-entries N",
    "DEBUG RELOAD",
    "VADD K VALUES 3 N N N V",
    "VSIM K ELE V COUNT N",
    "VREM K V",
];

pub type Command = Vec<String>;

/// The case of `seed`: so many commands, each of a shape and with what fills
/// it drawn.
pub fn case(seed: u64, commands: usize, wide: bool) -> Vec<Command> {
    let mut draw = Draw::new(seed);
    (0..commands)
        .map(|_| {
            let shapes = match wide && !draw.next().is_multiple_of(3) {
                true => MORE,
                false => SHAPES,
            };
            command(&mut draw, shapes)
        })
        .collect()
}

fn command(draw: &mut Draw, shapes: &[&str]) -> Command {
    let shape = draw.of(shapes);
    let mut words = Vec::new();
    for word in shape.split(' ') {
        match word {
            "K" => words.push(draw.of(KEYS).to_owned()),
            "V" => words.push(draw.of(VALUES).to_owned()),
            "N" => words.push(draw.of(NUMBERS).to_owned()),
            "N-N" => words.push(format!("{}-{}", draw.of(NUMBERS), draw.of(NUMBERS))),
            "M" => {
                for _ in 0..=draw.next() % 4 {
                    words.push(draw.of(KEYS).to_owned());
                    words.push(draw.of(VALUES).to_owned());
                }
            }
            word => words.push(word.to_owned()),
        }
    }
    words
}

/// The command as Redis reads it.
pub fn written(command: &[impl AsRef<str>]) -> Vec<u8> {
    let mut bytes = format!("*{}\r\n", command.len()).into_bytes();
    for word in command {
        let word = word.as_ref();
        bytes.extend(format!("${}\r\n{word}\r\n", word.len()).into_bytes());
    }
    bytes
}

/// How long the first reply in `bytes` is; none while it is not all there.
pub fn reply(bytes: &[u8]) -> Option<usize> {
    let end = bytes.windows(2).position(|two| two == b"\r\n")? + 2;
    let count = || -> Option<i64> { std::str::from_utf8(&bytes[1..end - 2]).ok()?.parse().ok() };
    match bytes[0] {
        b'$' => match usize::try_from(count()?) {
            Ok(long) => (bytes.len() >= end + long + 2).then_some(end + long + 2),
            Err(_) => Some(end),
        },
        b'*' => {
            let mut at = end;
            for _ in 0..count()?.max(0) {
                at += reply(bytes.get(at..)?)?;
            }
            Some(at)
        }
        _ => Some(end),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_seed_gives_its_case_again_and_another_seed_another() {
        for wide in [false, true] {
            assert_eq!(case(7, 20, wide), case(7, 20, wide));
            assert_ne!(case(7, 20, wide), case(8, 20, wide));
        }
    }

    #[test]
    fn a_reply_is_as_long_as_it_is_and_none_before_all_of_it_came() {
        for whole in [
            &b"+OK\r\n"[..],
            b"-ERR no\r\n",
            b":12\r\n",
            b"$-1\r\n",
            b"$3\r\nabc\r\n",
            b"*-1\r\n",
            b"*0\r\n",
            b"*2\r\n$1\r\na\r\n*1\r\n:1\r\n",
        ] {
            let mut more = whole.to_vec();
            more.extend(b"+OK\r\n");
            assert_eq!(reply(&more), Some(whole.len()));
            for cut in 0..whole.len() {
                assert_eq!(reply(&whole[..cut]), None, "{cut} of {whole:?}");
            }
        }
    }

    #[test]
    fn a_command_is_written_as_the_protocol_has_it() {
        assert_eq!(written(&["GET", "a"]), b"*2\r\n$3\r\nGET\r\n$1\r\na\r\n");
    }
}
