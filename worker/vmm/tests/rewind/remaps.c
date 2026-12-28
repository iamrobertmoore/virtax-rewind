/* A program for the guest of tests/rewind.rs. It maps the same addresses to
 * one set of pages, then to another, over and over, and reads them all the
 * time in between: what it reads must be of the set its own memory says is
 * mapped. On a processor put back with the translations it had kept from
 * after the point it reads the other set.
 *
 * It makes /tmp/remapped once it is under way. At the first wrong read it
 * says so on the console, which no rewind undoes, and ends. */

#define PAGES 64
#define PAGE 4096L
#define READS 400

typedef unsigned long word;

static long call(long n, long a, long b, long c, long d, long e, long f)
{
	long answer;
	register long r10 __asm__("r10") = d;
	register long r8 __asm__("r8") = e;
	register long r9 __asm__("r9") = f;
	__asm__ volatile("syscall"
			 : "=a"(answer)
			 : "a"(n), "D"(a), "S"(b), "d"(c), "r"(r10), "r"(r8), "r"(r9)
			 : "rcx", "r11", "memory");
	return answer;
}

enum { WRITE = 1, OPEN = 2, MMAP = 9, EXIT = 60, FTRUNCATE = 77, MEMFD = 319 };

static volatile word set;

static void say(const char *path, const char *what, long length)
{
	long file = call(OPEN, (long)path, 01 | 0100, 0644, 0, 0, 0);
	call(WRITE, file, (long)what, length, 0, 0, 0);
}

void _start(void)
{
	long file = call(MEMFD, (long)"sets", 0, 0, 0, 0, 0);
	call(FTRUNCATE, file, 2 * PAGES * PAGE, 0, 0, 0, 0);
	word *all = (word *)call(MMAP, 0, 2 * PAGES * PAGE, 3, 1, file, 0);
	for (long page = 0; page < 2 * PAGES; page++)
		all[page * PAGE / sizeof(word)] = page / PAGES;

	char *at = (char *)0x200000000000;
	for (word round = 0;; round++) {
		set ^= 1;
		/* Shared, there from the start, and in the place of what was. */
		call(MMAP, (long)at, PAGES * PAGE, 1, 1 | 0x10 | 0x8000, file, set * PAGES * PAGE);
		for (int reads = 0; reads < READS; reads++)
			for (long page = 0; page < PAGES; page++)
				if (*(volatile word *)(at + page * PAGE) != set) {
					say("/dev/console", "virtax-try: stale\n", 18);
					call(EXIT, 1, 0, 0, 0, 0, 0);
				}
		if (round == 100)
			say("/tmp/remapped", "x\n", 2);
	}
}
