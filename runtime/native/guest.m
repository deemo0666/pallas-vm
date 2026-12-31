#import <Foundation/Foundation.h>
#import <TargetConditionals.h>
#import <arpa/inet.h>
#import <dlfcn.h>
#import <mach-o/getsect.h>
#import <mach-o/loader.h>
#import <CommonCrypto/CommonDigest.h>
#import <node_api.h>
#import <os/lock.h>
#if TARGET_OS_IOS
#import <os/proc.h>
#endif
#import <stdatomic.h>
#import <sys/mman.h>
#import <fcntl.h>
#import <sys/stat.h>
#import <unistd.h>

// iOS can take a suspended app's listening sockets away. QEMU's forward into the guest is one:
// afterwards nothing answers on its port although the guest is still running. The monitor lets
// the forward be made again on another port. It is a pair of named pipes, which iOS leaves alone.
static uint16_t port;
static int monitor = -1;
static atomic_bool forwarding;

// Starting Linux takes some eleven seconds under the interpreter, loading a machine that has
// already started about two. So the first start saves the machine at the point where the guest
// service is up and nothing of that particular start is in it yet (no workspace mounted, the
// system disk read-only), and later starts load that state. The saved state is only as good as
// everything it was made from: it carries a description of the kernel, disks and programs, and is
// thrown away when any of them differs or when the guest has written to its system disk.
// QEMU starts stopped, with an image file of its own for the state. A state that does not load is
// thrown away too: Linux is then not to be had until the app starts again, which goes the long way.
static os_unfair_lock stateLock = OS_UNFAIR_LOCK_INIT;
static NSString *stateFolder;
/// What a saved machine is made from, and the settings of the machine itself.
static NSArray<NSString *> *stateSources;
static NSString *stateMachine;
/// The key the waiting guest service accepts: this start's own, or the one in a loaded state.
static NSString *resumeKey;
/// 0: this start saves no state. 1: it will, once the service waits. 2: saving. 3: done or failed.
static atomic_int saving;
static atomic_bool unusable;

static NSString *copyResumeKey(void) {
    os_unfair_lock_lock(&stateLock);
    NSString *value = [resumeKey copy];
    os_unfair_lock_unlock(&stateLock);
    return value;
}

static void setResumeKey(NSString *value) {
    NSString *copied = [value copy];
    os_unfair_lock_lock(&stateLock);
    resumeKey = copied;
    os_unfair_lock_unlock(&stateLock);
}

static NSString *copyStateFolder(void) {
    os_unfair_lock_lock(&stateLock);
    NSString *value = [stateFolder copy];
    os_unfair_lock_unlock(&stateLock);
    return value;
}

static void setStateFolder(NSString *value) {
    NSString *copied = [value copy];
    os_unfair_lock_lock(&stateLock);
    stateFolder = copied;
    os_unfair_lock_unlock(&stateLock);
}

static uint16_t availablePort(void) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return 0;
    struct sockaddr_in address = {.sin_len = sizeof(address), .sin_family = AF_INET,
                                 .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    socklen_t size = sizeof(address);
    BOOL ok = bind(fd, (struct sockaddr *)&address, size) == 0 &&
              getsockname(fd, (struct sockaddr *)&address, &size) == 0;
    close(fd);
    return ok ? ntohs(address.sin_port) : 0;
}

#if DSH_GUEST_DEFUNCT_TEST
// Test builds only (GuestShellDeviceTests): kills the guest forward's listening socket a few
// seconds after the app leaves the screen, as iOS does to a suspended app's sockets. Never compiled into a release.
static BOOL keepsDeadForward;
static void armDefunctTest(void) {
    const char *mode = getenv("DSH_GUEST_DEFUNCT_TEST");
    if (!mode) return;
    keepsDeadForward = !strcmp(mode, "keep");
    [NSNotificationCenter.defaultCenter addObserverForName:@"UIApplicationDidEnterBackgroundNotification" object:nil
                                                     queue:nil usingBlock:^(NSNotification *note) {
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC), dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
            // An app may not shut its own sockets down the way iOS does (EPERM), so QEMU's
            // listening socket is swapped for one that listens nowhere: the port refuses, and
            // the descriptor QEMU holds no longer names its forward.
            int swapped = 0, limit = getdtablesize();
            for (int fd = 0; fd < limit; ++fd) {
                struct sockaddr_in address;
                socklen_t size = sizeof(address);
                struct sockaddr_in peer;
                socklen_t peerSize = sizeof(peer);
                if (getsockname(fd, (struct sockaddr *)&address, &size) || address.sin_family != AF_INET ||
                    ntohs(address.sin_port) != port) continue;
                // Connections accepted on the port share its number; only the listener has no peer.
                if (getpeername(fd, (struct sockaddr *)&peer, &peerSize) == 0) continue;
                int dead = socket(AF_INET, SOCK_STREAM, 0);
                dup2(dead, fd);
                close(dead);
                ++swapped;
            }
            NSLog(@"DSHGuest test: %d listening socket(s) on port %u made dead, %d descriptors looked at", swapped, port, limit);
        });
    }];
}
#endif

/// 0 when something accepts on the loopback port, else the errno of the attempt.
static int refusal(uint16_t port) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return errno;
    struct sockaddr_in address = {.sin_len = sizeof(address), .sin_family = AF_INET,
                                 .sin_port = htons(port), .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    int error = connect(fd, (struct sockaddr *)&address, sizeof(address)) ? errno : 0;
    close(fd);
    return error;
}

/// The path QEMU is given for its monitor: it opens `<path>.in` and `<path>.out`.
static NSCondition *answered;
static NSMutableArray<NSDictionary *> *answers;

static BOOL qmpSucceeded(NSString *answer) {
    if (!answer.length) return NO;
    NSData *data = [answer dataUsingEncoding:NSUTF8StringEncoding];
    NSDictionary *reply = data ? [NSJSONSerialization JSONObjectWithData:data options:0 error:nil] : nil;
    return [reply isKindOfClass:NSDictionary.class] && reply[@"return"] != nil && reply[@"error"] == nil;
}

/// Counts the jobs' changes of state QEMU has announced.
static atomic_uint jobEvents;

static NSString *openMonitor(void) {
    NSString *path = [NSTemporaryDirectory() stringByAppendingPathComponent:@"dsh-guest-monitor"];
    NSString *inputPath = [path stringByAppendingString:@".in"], *outputPath = [path stringByAppendingString:@".out"];
    const char *input = inputPath.fileSystemRepresentation, *output = outputPath.fileSystemRepresentation;
    unlink(input);
    unlink(output);
    if (mkfifo(input, 0600) || mkfifo(output, 0600)) {
        unlink(input);
        unlink(output);
        return nil;
    }
    int replies = open(output, O_RDWR | O_CLOEXEC);
    monitor = open(input, O_RDWR | O_CLOEXEC);
    if (replies < 0 || monitor < 0) {
        if (replies >= 0) close(replies);
        if (monitor >= 0) { close(monitor); monitor = -1; }
        unlink(input);
        unlink(output);
        return nil;
    }
    answered = [NSCondition new];
    answers = [NSMutableArray array];
    // One JSON object a line. Answers to commands are kept for whoever asked; events are dropped, but
    // a job's change of state wakes stateJob(). Somebody has to read in any case: a full pipe would stall QEMU.
    [NSThread detachNewThreadWithBlock:^{
        NSMutableData *pending = [NSMutableData data];
        char bytes[4096];
        ssize_t count;
        while ((count = read(replies, bytes, sizeof(bytes))) > 0) {
            @autoreleasepool {
                [pending appendBytes:bytes length:count];
                for (;;) {
                    const char *start = pending.bytes, *end = memchr(start, '\n', pending.length);
                    if (!end) break;
                    NSData *lineData = [NSData dataWithBytes:start length:end - start];
                    [pending replaceBytesInRange:NSMakeRange(0, end - start + 1) withBytes:NULL length:0];
                    NSDictionary *json = [NSJSONSerialization JSONObjectWithData:lineData options:0 error:nil];
                    if ([json isKindOfClass:NSDictionary.class] && [json[@"event"] isEqual:@"JOB_STATUS_CHANGE"]) {
                        [answered lock];
                        atomic_fetch_add(&jobEvents, 1);
                        [answered broadcast];
                        [answered unlock];
                    } else if ([json isKindOfClass:NSDictionary.class] && (json[@"return"] != nil || json[@"error"] != nil)) {
                        NSString *line = [[NSString alloc] initWithData:lineData encoding:NSUTF8StringEncoding];
                        if (line) {
                            [answered lock];
                            [answers addObject:@{@"line": line, @"json": json}];
                            [answered broadcast];
                            [answered unlock];
                        }
                    }
                }
            }
        }
        close(replies);
    }];
    return path;
}

/// Sends one command to QEMU and returns its answer, or nil after `seconds` without one.
static NSString *ask(NSString *command, NSTimeInterval seconds) {
    static NSLock *turn;
    static dispatch_once_t once;
    static atomic_int nextId;
    dispatch_once(&once, ^{ turn = [NSLock new]; });
    if (monitor < 0 || !command.length) return nil;
    int reqId = atomic_fetch_add(&nextId, 1) + 1;
    NSString *tagged = [command hasPrefix:@"{"]
        ? [NSString stringWithFormat:@"{\"id\":%d,%@", reqId, [command substringFromIndex:1]]
        : command;
    [turn lock];
    NSString *line = [tagged stringByAppendingString:@"\n"];
    const char *utf8 = line.UTF8String;
    NSString *answer = nil;
    if (utf8 && write(monitor, utf8, strlen(utf8)) > 0) {
        NSDate *limit = [NSDate dateWithTimeIntervalSinceNow:seconds];
        [answered lock];
        for (;;) {
            NSUInteger match = NSNotFound;
            for (NSUInteger i = 0; i < answers.count; ++i) {
                id ident = answers[i][@"json"][@"id"];
                if (!ident || [ident intValue] == reqId) {
                    match = i;
                    break;
                }
                if ([ident intValue] < reqId) {
                    [answers removeObjectAtIndex:i--];
                }
            }
            if (match != NSNotFound) {
                answer = answers[match][@"line"];
                [answers removeObjectAtIndex:match];
                break;
            }
            if (![answered waitUntilDate:limit]) break;
        }
        [answered unlock];
    }
    [turn unlock];
    return answer;
}

/// QEMU answers nothing until this exchange has taken place.
static void greetMonitor(void) {
    static NSLock *greetLock;
    static dispatch_once_t once;
    static atomic_bool greeted;
    dispatch_once(&once, ^{ greetLock = [NSLock new]; });
    if (atomic_load(&greeted)) return;
    [greetLock lock];
    if (!atomic_load(&greeted)) {
        NSString *reply = ask(@"{\"execute\":\"qmp_capabilities\"}", 30);
        if (qmpSucceeded(reply) || [reply containsString:@"already"]) atomic_store(&greeted, true);
    }
    [greetLock unlock];
}

static NSString *human(NSString *command) {
    return [NSString stringWithFormat:@"{\"execute\":\"human-monitor-command\",\"arguments\":{\"command-line\":\"%@\"}}", command];
}

/// Has QEMU forward a fresh loopback port into the guest, and switches to it once it accepts.
static void forwardAgain(void) {
    uint16_t next = availablePort();
    if (!next || monitor < 0) return;
    greetMonitor();
    // The old forward's socket may be beyond removing; the failure is harmless.
    ask(human([NSString stringWithFormat:@"hostfwd_remove n tcp:127.0.0.1:%u", port]), 5);
    ask(human([NSString stringWithFormat:@"hostfwd_add n tcp:127.0.0.1:%u-10.0.2.15:3080", next]), 5);
    for (int i = 0; i < 60; ++i) {
        if (refusal(next) == 0) {
            NSLog(@"DSHGuest forward moved from port %u to %u", port, next);
            port = next;
            return;
        }
        usleep(50000);
    }
    NSLog(@"DSHGuest forward to port %u was not made", next);
}

/// For the app's Bonjour bridge (App/LanServices.swift, which finds it with dlsym): has QEMU forward a
/// fresh loopback port to `guestPort` on the guest, and returns that port; 0 when Linux is not
/// running or QEMU refused. With `guestPort` 0, removes the forward on `hostPort` instead.
uint16_t dsh_guest_forward(uint16_t guestPort, uint16_t hostPort) {
    if (!atomic_load(&forwarding) || monitor < 0) return 0;
    greetMonitor();
    if (!guestPort) {
        ask(human([NSString stringWithFormat:@"hostfwd_remove n tcp:127.0.0.1:%u", hostPort]), 5);
        return 0;
    }
    uint16_t next = availablePort();
    if (!next) return 0;
    NSString *answer = ask(human([NSString stringWithFormat:@"hostfwd_add n tcp:127.0.0.1:%u-10.0.2.15:%u", next, guestPort]), 5);
    // Success is an empty human-monitor answer; a refusal comes back as text in "return".
    NSData *data = [answer dataUsingEncoding:NSUTF8StringEncoding];
    NSDictionary *reply = data ? [NSJSONSerialization JSONObjectWithData:data options:0 error:nil] : nil;
    id text = [reply isKindOfClass:NSDictionary.class] ? reply[@"return"] : nil;
    return [text isKindOfClass:NSString.class] && ![text length] ? next : 0;
}

static NSString *statePath(NSString *name) {
    NSString *folder = copyStateFolder();
    return folder ? [folder stringByAppendingPathComponent:name] : nil;
}

static void dropState(void) {
    NSString *folder = copyStateFolder();
    if (!folder) return;
    for (NSString *name in @[@"machine.qcow2", @"machine.plist", @"loading"])
        [NSFileManager.defaultManager removeItemAtPath:[folder stringByAppendingPathComponent:name] error:nil];
}

static NSString *digest(NSString *path) {
    NSFileHandle *file = [NSFileHandle fileHandleForReadingAtPath:path];
    if (!file) return nil;
    CC_SHA256_CTX context;
    CC_SHA256_Init(&context);
    for (;;) {
        @autoreleasepool {
            NSData *chunk = [file readDataOfLength:1 << 20];
            if (!chunk.length) break;
            CC_SHA256_Update(&context, chunk.bytes, (CC_LONG)chunk.length);
        }
    }
    unsigned char bytes[CC_SHA256_DIGEST_LENGTH];
    CC_SHA256_Final(bytes, &context);
    NSMutableString *hex = [NSMutableString string];
    for (unsigned i = 0; i < sizeof(bytes); ++i) [hex appendFormat:@"%02x", bytes[i]];
    return hex;
}

/// Fast integrity fingerprint of a snapshot file: size plus the first and last 64 KiB.
static NSString *quickDigest(NSString *path) {
    struct stat info;
    if (stat(path.fileSystemRepresentation, &info) != 0) return nil;
    NSFileHandle *file = [NSFileHandle fileHandleForReadingAtPath:path];
    if (!file) return nil;
    CC_SHA256_CTX context;
    CC_SHA256_Init(&context);
    int64_t size = info.st_size;
    CC_SHA256_Update(&context, &size, sizeof(size));
    const NSUInteger window = 64 << 10;
    @autoreleasepool {
        NSData *head = [file readDataOfLength:window];
        if (head.length) CC_SHA256_Update(&context, head.bytes, (CC_LONG)head.length);
        if (size > (int64_t)window) {
            [file seekToFileOffset:(unsigned long long)(size - (int64_t)window)];
            NSData *tail = [file readDataOfLength:window];
            if (tail.length) CC_SHA256_Update(&context, tail.bytes, (CC_LONG)tail.length);
        }
    }
    [file closeFile];
    unsigned char bytes[CC_SHA256_DIGEST_LENGTH];
    CC_SHA256_Final(bytes, &context);
    NSMutableString *hex = [NSMutableString string];
    for (unsigned i = 0; i < sizeof(bytes); ++i) [hex appendFormat:@"%02x", bytes[i]];
    return hex;
}

/// The identifier the linker gave a program file. Unlike its bytes, it stays when the file is signed again.
static NSString *linkIdentifier(NSString *path) {
    NSFileHandle *file = [NSFileHandle fileHandleForReadingAtPath:path];
    NSData *start = [file readDataOfLength:1 << 16];
    const struct mach_header_64 *header = start.bytes;
    if (start.length < sizeof(*header) || header->magic != MH_MAGIC_64) return nil;
    const uint8_t *at = (const uint8_t *)(header + 1), *end = (const uint8_t *)start.bytes + start.length;
    for (uint32_t i = 0; i < header->ncmds && at + sizeof(struct load_command) <= end; ++i) {
        const struct load_command *command = (const struct load_command *)at;
        if (command->cmd == LC_UUID && at + sizeof(struct uuid_command) <= end)
            return [[NSUUID alloc] initWithUUIDBytes:((const struct uuid_command *)at)->uuid].UUIDString;
        if (command->cmdsize < sizeof(*command)) break;
        at += command->cmdsize;
    }
    return nil;
}

/// A file's size and time of last change.
static NSDictionary *stamp(NSString *path) {
    struct stat info;
    if (stat(path.fileSystemRepresentation, &info)) return nil;
    return @{@"size": @(info.st_size), @"seconds": @(info.st_mtimespec.tv_sec), @"nanoseconds": @(info.st_mtimespec.tv_nsec)};
}

/// What a saved machine was made from: the guest's kernel and disks from the app by content (installing
/// the same build again gives them new times), the two programs by the linker's identifier, and
/// the system disk, last in the list, by size and time alone.
static NSArray<NSDictionary *> *sources(void) {
    NSMutableArray *list = [NSMutableArray array];
    for (NSString *path in stateSources) {
        NSMutableDictionary *entry = [stamp(path) mutableCopy];
        if (!entry) return nil;
        if ([path hasSuffix:@".framework/qemu-aarch64-softmmu"] || [path hasSuffix:@".framework/DshSystem"]) {
            if (!(entry[@"link"] = linkIdentifier(path))) return nil;
        } else if (path != stateSources.lastObject && !(entry[@"digest"] = digest(path))) return nil;
        [list addObject:entry];
    }
    return list;
}

/// Whether the files are still the ones the record describes; brings the record's times up to date.
static BOOL unchanged(NSMutableDictionary *record) {
    NSArray<NSDictionary *> *recorded = record[@"sources"];
    if (![record[@"machine"] isEqual:stateMachine] || recorded.count != stateSources.count) return NO;
    NSMutableArray *current = [NSMutableArray array];
    BOOL moved = NO;
    for (NSUInteger i = 0; i < recorded.count; ++i) {
        NSMutableDictionary *now = [stamp(stateSources[i]) mutableCopy];
        NSString *sum = recorded[i][@"digest"], *link = recorded[i][@"link"];
        if (!now) return NO;
        if (link) {
            if (![linkIdentifier(stateSources[i]) isEqual:link]) return NO;
        } else {
            if (![now[@"size"] isEqual:recorded[i][@"size"]]) return NO;
            if (![now[@"seconds"] isEqual:recorded[i][@"seconds"]] || ![now[@"nanoseconds"] isEqual:recorded[i][@"nanoseconds"]]) {
                if (!sum || ![digest(stateSources[i]) isEqual:sum]) return NO;
                moved = YES;
            }
        }
        now[@"digest"] = sum;
        now[@"link"] = link;
        [current addObject:now];
    }
    if (moved) {
        record[@"sources"] = current;
        [record writeToFile:statePath(@"machine.plist") atomically:YES];
    }
    return YES;
}

/// The key of a saved machine that may be loaded now, or nil. Leaves no state behind that may not.
static NSString *loadableState(void) {
    NSFileManager *fm = NSFileManager.defaultManager;
    NSMutableDictionary *record = [NSMutableDictionary dictionaryWithContentsOfFile:statePath(@"machine.plist")];
    NSString *image = statePath(@"machine.qcow2");
    NSDictionary *now = stamp(image);
    BOOL imageOK = NO;
    if (now && [now[@"size"] isEqual:record[@"size"]]) {
        if ([record[@"quickDigest"] isKindOfClass:NSString.class]) {
            NSDictionary *savedStamp = [record[@"stamp"] isKindOfClass:NSDictionary.class] ? record[@"stamp"] : nil;
            BOOL timeMatch = savedStamp &&
                [now[@"seconds"] isEqual:savedStamp[@"seconds"]] &&
                [now[@"nanoseconds"] isEqual:savedStamp[@"nanoseconds"]];
            imageOK = timeMatch && [quickDigest(image) isEqual:record[@"quickDigest"]];
        } else if ([record[@"digest"] isKindOfClass:NSString.class]) {
            imageOK = [digest(image) isEqual:record[@"digest"]];
        }
    }
    // "loading" is still there when the last attempt took the app down with it.
    BOOL sound = record && stateSources && ![fm fileExistsAtPath:statePath(@"loading")] &&
        [record[@"key"] isKindOfClass:NSString.class] && unchanged(record) && imageOK;
    if (!sound) dropState();
    return sound ? record[@"key"] : nil;
}

/// Has QEMU save the machine into its state image, or load it from there. YES when that worked.
/// `seconds` is time the app was running: while it is suspended QEMU stands still too, and coming back
/// after a minute is no reason to give up on a job that has only just begun.
static BOOL stateJob(NSString *command, NSTimeInterval seconds) {
    static int serial;
    NSString *name = [NSString stringWithFormat:@"state%d", ++serial];
    NSString *answer = ask([NSString stringWithFormat:@"{\"execute\":\"%@\",\"arguments\":{\"job-id\":\"%@\",\"tag\":\"machine\","
        "\"vmstate\":\"state\",\"devices\":[\"state\"]}}", command, name], 30);
    if (answer && !qmpSucceeded(answer)) {
        NSLog(@"DSHGuest %@ was refused: %@", command, answer);
        return NO;
    }
    CFAbsoluteTime turn = CFAbsoluteTimeGetCurrent();
    while (seconds > 0) {
        @autoreleasepool {
            // No round takes longer than its question below may; more than that was a suspension.
            CFAbsoluteTime before = turn;
            turn = CFAbsoluteTimeGetCurrent();
            seconds -= MIN(MAX(turn - before, 0), 10);
            // Taken before asking: a change announced meanwhile is not waited for again below.
            unsigned seen = atomic_load(&jobEvents);
            NSString *jobs = ask(@"{\"execute\":\"query-jobs\"}", 10);
            if (!jobs) {
                usleep(100000);
                continue;
            }
            // One job at a time is ever under way here.
            if ([jobs containsString:@"\"status\": \"concluded\""]) {
                ask([NSString stringWithFormat:@"{\"execute\":\"job-dismiss\",\"arguments\":{\"id\":\"%@\"}}", name], 10);
                if (![jobs containsString:@"\"error\""]) return YES;
                NSLog(@"DSHGuest %@ failed: %@", command, jobs);
                return NO;
            }
            // Until QEMU announces the next change, asking again now and then in case one went unseen.
            NSDate *next = [NSDate dateWithTimeIntervalSinceNow:0.25];
            [answered lock];
            while (atomic_load(&jobEvents) == seen && [answered waitUntilDate:next]) {}
            [answered unlock];
        }
    }
    NSLog(@"DSHGuest %@ did not end in time", command);
    return NO;
}

/// Sets the stopped machine going: from the saved state when there is a sound one, else from the start.
static void launch(NSString *saved) {
    @autoreleasepool {
        CFAbsoluteTime started = CFAbsoluteTimeGetCurrent();
        greetMonitor();
        if (saved) {
            // Still there at the next launch if loading takes the app down with it.
            [NSData.data writeToFile:statePath(@"loading") atomically:NO];
            BOOL loaded = stateJob(@"snapshot-load", 60);
            if (!loaded) {
                // This QEMU has no kernel to start the long way with (runGuest): the next app start has.
                dropState();
                atomic_store(&unusable, true);
                return;
            }
            setResumeKey(saved);
            NSLog(@"DSHGuest machine loaded in %.2f s", CFAbsoluteTimeGetCurrent() - started);
            [NSFileManager.defaultManager removeItemAtPath:statePath(@"loading") error:nil];
            // Running first, the record after: the machine no longer touches the image once it runs.
            if (!qmpSucceeded(ask(@"{\"execute\":\"cont\"}", 10))) atomic_store(&unusable, true);
            // Loading rewrites parts of the image's bookkeeping: the record follows.
            NSString *image = statePath(@"machine.qcow2");
            NSMutableDictionary *record = [NSMutableDictionary dictionaryWithContentsOfFile:statePath(@"machine.plist")];
            NSDictionary *now = stamp(image);
            NSString *quick = quickDigest(image);
            if (record && now && quick) {
                record[@"quickDigest"] = quick;
                record[@"stamp"] = now;
                record[@"size"] = now[@"size"];
                [record removeObjectForKey:@"digest"];
                [record writeToFile:statePath(@"machine.plist") atomically:YES];
            } else dropState();
            return;
        }
        if (stateSources) atomic_store(&saving, 1);
        if (!qmpSucceeded(ask(@"{\"execute\":\"cont\"}", 10))) atomic_store(&unusable, true);
    }
}

/// Saves the machine, which must be at the point where its service waits for the app.
static void saveState(void) {
    @autoreleasepool {
        CFAbsoluteTime started = CFAbsoluteTimeGetCurrent();
        NSString *image = statePath(@"machine.qcow2");
        BOOL saved = stateJob(@"snapshot-save", 120);
        NSDictionary *now = saved ? stamp(image) : nil;
        NSString *quick = saved ? quickDigest(image) : nil;
        // Described as they are now: the guest may have completed its system disk earlier in this
        // start, and leaves it alone from here on.
        NSArray *made = sources();
        NSString *key = copyResumeKey();
        if (now && quick && made && key &&
            [@{@"machine": stateMachine, @"sources": made, @"key": key, @"size": now[@"size"], @"stamp": now, @"quickDigest": quick}
                writeToFile:statePath(@"machine.plist") atomically:YES]) {
            NSLog(@"DSHGuest machine saved in %.2f s, %@ bytes", CFAbsoluteTimeGetCurrent() - started, now[@"size"]);
        } else {
            NSLog(@"DSHGuest machine was not saved");
            dropState();
        }
        atomic_store(&saving, 3);
    }
}

/// Whether the process can still take address space for a guest with this much memory (MB) and the
/// interpreter's code buffer beside it. QEMU ends the whole app when it cannot (`cannot set up guest
/// memory`), which happens after the app has been running for hours; so this is asked first.
static BOOL roomFor(unsigned long long megabytes, unsigned long long tbMegabytes) {
    size_t ram = (size_t)megabytes << 20, code = (size_t)(tbMegabytes + 64) << 20;
#if TARGET_OS_IOS
    size_t available = os_proc_available_memory();
    if (available > 0 && available < (ram / 2) + ((size_t)tbMegabytes << 20)) return NO;
#endif
    void *a = mmap(NULL, ram, PROT_NONE, MAP_ANON | MAP_PRIVATE, -1, 0);
    if (a == MAP_FAILED) return NO;
    void *b = mmap(NULL, code, PROT_NONE, MAP_ANON | MAP_PRIVATE, -1, 0);
    munmap(a, ram);
    if (b == MAP_FAILED) return NO;
    munmap(b, code);
    return YES;
}

// The guest's memory, so that the phone pays only for what the guest has written. QEMU's own way costs
// all of it: saving or loading a machine reads every page, and on iOS reading an untouched anonymous
// page makes it a real one (1 GB each time Linux starts); and it hands back what the guest has freed
// with MADV_DONTNEED, which iOS takes without giving anything back.
// So two of QEMU's imports lead here. The memory is private mappings of one small empty file, over and
// over: pages only read are the file's, which cost the app nothing and the phone no more than that one
// file, and pages written are the app's own, never the file's. (One file as large as the memory filled
// the phone's memory with its empty pages at every start, and iOS made room by compressing the app.)
// Mapping a range again gives its pages back.
// The two flash chips of QEMU's `virt` machine, 64 MB each and empty here, are saved and loaded with
// the rest and cost the same without this.
static const size_t tile = 16 << 20, flashSize = 64 << 20;
static size_t guestSize;
static char *guestMemory;
static int emptyFile = -1;

/// Maps `size` bytes from `from` on, in the block at `base`, as untouched memory.
static BOOL mapEmpty(char *base, size_t from, size_t size) {
    while (size) {
        size_t into = from % tile, part = MIN(size, tile - into);
        if (mmap(base + from, part, PROT_READ | PROT_WRITE, MAP_FIXED | MAP_PRIVATE, emptyFile, (off_t)into) == MAP_FAILED) return NO;
        from += part;
        size -= part;
    }
    return YES;
}

static void *guestMap(void *address, size_t size, int protection, int flags, int fd, off_t offset) {
    void *memory = mmap(address, size, protection, flags, fd, offset);
    BOOL ram = !guestMemory && size == guestSize;
    if (memory == MAP_FAILED || emptyFile < 0 || !(ram || size == flashSize) ||
        !(protection & PROT_WRITE) || !(flags & MAP_ANON) || (flags & MAP_SHARED)) return memory;
    // Halfway is no good: the block becomes QEMU's own kind again.
    if (!mapEmpty(memory, 0, size)) return mmap(memory, size, protection, flags | MAP_FIXED, fd, offset);
    if (ram) guestMemory = memory;
    return memory;
}

static int guestAdvise(void *address, size_t size, int advice) {
    char *start = address;
    if (guestMemory && advice == MADV_DONTNEED && start >= guestMemory && size <= guestSize &&
        (size_t)(start - guestMemory) <= guestSize - size) {
        // Untouched again. A failure leaves the old pages, which is what QEMU's own call does.
        mapEmpty(guestMemory, (size_t)(start - guestMemory), size);
        return 0;
    }
    return madvise(address, size, advice);
}

/// Has the image holding `inside` call `replacement` where it calls the system's `original`.
static BOOL redirect(const void *inside, const void *original, const void *replacement) {
    Dl_info info;
    if (!dladdr(inside, &info)) return NO;
    const struct mach_header_64 *header = info.dli_fbase;
    unsigned long size = 0;
    void **slots = (void **)getsectiondata(header, "__DATA_CONST", "__got", &size);
    for (unsigned long i = 0; slots && i < size / sizeof(void *); ++i) {
        if (slots[i] != original) continue;
        // dyld leaves the table read-only.
        uintptr_t page = (uintptr_t)&slots[i] & ~((uintptr_t)getpagesize() - 1);
        if (mprotect((void *)page, getpagesize(), PROT_READ | PROT_WRITE)) return NO;
        slots[i] = (void *)replacement;
        mprotect((void *)page, getpagesize(), PROT_READ);
        return YES;
    }
    return NO;
}

/// Before QEMU starts. Whatever fails here leaves QEMU with its own way.
static void lendGuestMemory(const void *insideQEMU, size_t size) {
    char path[PATH_MAX];
    snprintf(path, sizeof(path), "%sguest-memory-XXXXXX", NSTemporaryDirectory().fileSystemRepresentation);
    int fd = mkstemp(path);
    if (fd < 0) { NSLog(@"DSHGuest memory file: errno %d", errno); return; }
    unlink(path);
    // Never written, so there is nothing in it to protect; readable while the phone is locked, or the
    // guest's next read then would end the app. Nothing is kept of what is read from it either way.
#if TARGET_OS_IOS && !TARGET_OS_SIMULATOR
    if (fcntl(fd, F_SETPROTECTIONCLASS, 4)) { NSLog(@"DSHGuest memory file class: errno %d", errno); close(fd); return; }
#endif
    if (ftruncate(fd, (off_t)tile)) { NSLog(@"DSHGuest memory file size: errno %d", errno); close(fd); return; }
    guestSize = size;
    emptyFile = fd;
    // Giving back maps the file again, which is only right for memory that came from it: advice first.
    if (!redirect(insideQEMU, madvise, guestAdvise) || !redirect(insideQEMU, mmap, guestMap)) {
        NSLog(@"DSHGuest memory stays QEMU's own");
        emptyFile = -1;
        close(fd);
    }
}

static unsigned long long tbSizeForMemory(unsigned long long megabytes) {
    return megabytes >= 1024 ? 192 : megabytes >= 768 ? 128 : 96;
}

static void runGuest(NSString *workspace, NSString *key, uint16_t port) {
    NSFileManager *fm = NSFileManager.defaultManager;
    NSURL *dir = [fm URLForDirectory:NSApplicationSupportDirectory inDomain:NSUserDomainMask
                      appropriateForURL:nil create:YES error:nil];
    NSURL *disk = [dir URLByAppendingPathComponent:@"linux-tools-v1.qcow2"];
    NSBundle *bundle = NSBundle.mainBundle;
    NSString *assets = [bundle.resourcePath stringByAppendingPathComponent:@"LinuxTools"];
    if (![fm fileExistsAtPath:disk.path]) {
        NSString *partial = [disk.path stringByAppendingString:@".partial"];
        [fm removeItemAtPath:partial error:nil];
        if (![fm copyItemAtPath:[assets stringByAppendingPathComponent:@"dsh.qcow2"] toPath:partial error:nil] ||
            ![fm moveItemAtPath:partial toPath:disk.path error:nil]) {
            atomic_store(&unusable, true);
            return;
        }
    }
    [disk setResourceValue:@YES forKey:NSURLIsExcludedFromBackupKey error:nil];
    if (chmod(disk.fileSystemRepresentation, 0600)) { atomic_store(&unusable, true); return; }
    NSString *lib = [bundle.privateFrameworksPath stringByAppendingPathComponent:@"qemu-aarch64-softmmu.framework/qemu-aarch64-softmmu"];
    void *handle = dlopen(lib.fileSystemRepresentation, RTLD_NOW | RTLD_LOCAL);
    if (!handle) { atomic_store(&unusable, true); return; }
    int (*initialize)(int, const char **, const char **) = dlsym(handle, "qemu_init");
    void (*run)(void) = dlsym(handle, "qemu_main_loop");
    if (!initialize || !run) { atomic_store(&unusable, true); return; }
    NSString *monitorPath = openMonitor();
    NSString *kernel = [assets stringByAppendingPathComponent:@"vmlinuz-virt"], *initrd = [assets stringByAppendingPathComponent:@"shell-initrd"];
    NSString *tools = [assets stringByAppendingPathComponent:@"tools.qcow2"];
    // Memory: npm alone needs about 300 MB to unpack a large package (Claude Code's is a 365 MB
    // program), and such programs need as much again to run, which 384 MB cannot hold. QEMU takes
    // host memory only as the guest touches it. Phones with less memory keep the old amount.
    unsigned long long physical = NSProcessInfo.processInfo.physicalMemory >> 20;
    NSString *memory = physical >= 5600 ? @"1024" : physical >= 3600 ? @"768" : @"384";
    // Less when the address space is short (a smaller machine does not load the saved one, and
    // starts the long way); none at all rather than QEMU taking the app down with it.
    while (!roomFor(memory.longLongValue, tbSizeForMemory(memory.longLongValue))) {
        NSLog(@"DSHGuest no room for %@ MB", memory);
        if ([memory isEqualToString:@"384"]) { atomic_store(&unusable, true); return; }
        memory = [memory isEqualToString:@"1024"] ? @"768" : @"384";
    }
    unsigned long long tbSize = tbSizeForMemory(memory.longLongValue);
    // Two processors, each on a thread of its own: the phone has two fast cores. More would
    // land on the slow ones, which run a guest processor at a third of the speed.
    stateMachine = [NSString stringWithFormat:@"virt cortex-a72 smp2 multi %@ tb%llu rng balloon", memory, tbSize];
    // The home folder (/root, mounted by the guest service): what is installed and set up in Linux is kept
    // there between starts. Made from an empty image once; not backed up, it can be installed again.
    NSURL *homeDisk = [dir URLByAppendingPathComponent:@"linux-home.qcow2"];
    if (![fm fileExistsAtPath:homeDisk.path]) {
        NSString *partial = [homeDisk.path stringByAppendingString:@".partial"];
        [fm removeItemAtPath:partial error:nil];
        if ([fm copyItemAtPath:[assets stringByAppendingPathComponent:@"home-empty.qcow2"] toPath:partial error:nil])
            [fm moveItemAtPath:partial toPath:homeDisk.path error:nil];
    }
    [homeDisk setResourceValue:@YES forKey:NSURLIsExcludedFromBackupKey error:nil];
    BOOL haveHome = [fm fileExistsAtPath:homeDisk.path] && !chmod(homeDisk.fileSystemRepresentation, 0600);
    // A saved machine has the devices it was saved with.
    if (haveHome) stateMachine = [stateMachine stringByAppendingString:@" home"];
    NSString *own = [bundle.privateFrameworksPath stringByAppendingPathComponent:@"DshSystem.framework/DshSystem"];
    // Beside the system disk, which it has to match; it can be made again, so it stays out of backups.
    NSURL *folder = [dir URLByAppendingPathComponent:@"linux-machine-state" isDirectory:YES];
    [fm createDirectoryAtURL:folder withIntermediateDirectories:YES attributes:nil error:nil];
    [folder setResourceValue:@YES forKey:NSURLIsExcludedFromBackupKey error:nil];
    setStateFolder(folder.path);
    if (monitorPath) stateSources = @[kernel, initrd, tools, lib, own, disk.path];
    CFAbsoluteTime began = CFAbsoluteTimeGetCurrent();
    NSString *saved = loadableState();
    NSLog(@"DSHGuest saved machine %@, checked in %.2f s", saved ? @"fits" : @"absent or outdated", CFAbsoluteTimeGetCurrent() - began);
    // A saved machine has its kernel in memory already. QEMU keeps the one it is given for as long as it
    // runs, unpacked and twice over (80 MB with the initramfs), so it gets a few zeros instead.
    NSString *noKernel = saved ? statePath(@"no-kernel") : nil;
    if (noKernel && ![[NSMutableData dataWithLength:65536] writeToFile:noKernel atomically:YES]) noKernel = nil;
    // Without a state to load, an empty image for this start to save one into.
    NSString *image = statePath(@"machine.qcow2");
    if (stateSources && !saved) {
        [fm createDirectoryAtPath:copyStateFolder() withIntermediateDirectories:YES attributes:nil error:nil];
        if (![fm copyItemAtPath:[assets stringByAppendingPathComponent:@"machine-empty.qcow2"] toPath:image error:nil]) stateSources = nil;
    }
    NSArray<NSString *> *args = @[@"qemu-system-aarch64", @"-nodefaults", @"-no-user-config",
        @"-machine", @"virt", @"-cpu", @"cortex-a72", @"-smp", @"2",
        @"-accel", [NSString stringWithFormat:@"tcg,thread=multi,tb-size=%llu", tbSize],
        @"-m", memory, @"-display", @"none", @"-monitor", @"none", @"-serial", @"null",
        @"-kernel", noKernel ?: kernel, @"-append", @"rdinit=/dsh-init panic=0",
        // Not on the kernel command line, which every process in the guest can read: the guest's
        // first program reads the key from the firmware configuration device and removes the driver.
        @"-fw_cfg", [@"name=opt/dsh.local/key,string=" stringByAppendingString:key],
        @"-device", @"virtio-rng-device",
        @"-device", @"virtio-balloon-device,free-page-reporting=on",
        @"-drive", [NSString stringWithFormat:@"if=none,id=root,format=qcow2,file=%@", disk.path],
        @"-device", @"virtio-blk-device,drive=root,serial=dsh-system",
        @"-drive", [NSString stringWithFormat:@"if=none,id=tools,readonly=on,format=qcow2,file=%@", tools],
        @"-device", @"virtio-blk-device,drive=tools,serial=dsh-tools",
        @"-fsdev", [NSString stringWithFormat:@"local,id=files,path=%@,security_model=mapped-xattr", workspace],
        @"-device", @"virtio-9p-device,fsdev=files,mount_tag=workspace",
        @"-netdev", [NSString stringWithFormat:@"user,id=n,hostfwd=tcp:127.0.0.1:%u-10.0.2.15:3080",port],
        @"-device", @"virtio-net-device,netdev=n"];
    // Errors are passed to the guest rather than stopping the machine (a full phone, for one).
    // Never part of a saved machine: the guest mounts it only after the point where one is saved.
    if (haveHome) args = [args arrayByAddingObjectsFromArray:@[
        @"-drive", [NSString stringWithFormat:@"if=none,id=home,format=qcow2,werror=report,rerror=report,file=%@", homeDisk.path],
        @"-device", @"virtio-blk-device,drive=home,serial=dsh-home"]];
    if (!noKernel) args = [args arrayByAddingObjectsFromArray:@[@"-initrd", initrd]];
    if (monitorPath) args = [args arrayByAddingObjectsFromArray:@[
        @"-chardev", [@"pipe,id=monitor,path=" stringByAppendingString:monitorPath],
        @"-mon", @"chardev=monitor,mode=control",
        // Stopped until the monitor says how to begin.
        @"-S"]];
    if (stateSources) args = [args arrayByAddingObjectsFromArray:@[
        @"-blockdev", [@"driver=qcow2,node-name=state,file.driver=file,file.filename=" stringByAppendingString:image]]];
    const char *argv[args.count + 1];
    for (NSUInteger i = 0; i < args.count; ++i) argv[i] = args[i].UTF8String;
    argv[args.count] = NULL;
    const char *env[] = {NULL};
    lendGuestMemory(initialize, (size_t)memory.longLongValue << 20);
    if (initialize((int)args.count, argv, env)) { atomic_store(&unusable, true); return; }
    NSLog(@"DSHGuest memory %@", guestMemory ? @"on demand" : @"QEMU's own");
    // QEMU answers its monitor from the loop below.
    if (monitorPath) [NSThread detachNewThreadWithBlock:^{ launch(saved); }];
    NSLog(@"DSHGuest %@", saved ? @"loads a saved machine" : @"starts");
    atomic_store(&forwarding, true);
    run();
}

static NSString *workspacePath;

napi_value start_guest(napi_env env, napi_callback_info info) {
    @autoreleasepool {
        static dispatch_once_t once;
        static NSString *key;
        dispatch_once(&once, ^{
#if DSH_GUEST_DEFUNCT_TEST
            armDefunctTest();
#endif
            NSFileManager *fm = NSFileManager.defaultManager;
            NSURL *docs = [fm URLForDirectory:NSDocumentDirectory inDomain:NSUserDomainMask appropriateForURL:nil create:YES error:nil];
            NSString *workspace = [[docs URLByAppendingPathComponent:@"workspace"] URLByResolvingSymlinksInPath].path;
            workspacePath = workspace;
            port = availablePort();
            uint8_t bytes[32];
            arc4random_buf(bytes,sizeof(bytes));
            NSMutableString *hex = [NSMutableString stringWithCapacity:sizeof(bytes)*2];
            for (unsigned i=0;i<sizeof(bytes);++i) [hex appendFormat:@"%02x",bytes[i]];
            key = [hex copy];
            setResumeKey(key);
            if (port && workspace) {
                [NSThread detachNewThreadWithBlock:^{
                    @autoreleasepool {
                        runGuest(workspace, key, port);
                    }
                }];
            } else {
                atomic_store(&unusable, true);
            }
        });
        if (atomic_load(&forwarding)) {
            int error = refusal(port);
            if (error) NSLog(@"DSHGuest port %u does not accept: errno %d", port, error);
#if DSH_GUEST_DEFUNCT_TEST
            if (keepsDeadForward) error = 0;
#endif
            // Refused: nothing listens there any more. Any other failure came from behind a forward that is
            // still there (the guest resets connections until its service listens).
            if (error == ECONNREFUSED) forwardAgain();
        }
        napi_value result, number, string;
        napi_create_object(env, &result);
        napi_create_uint32(env, port, &number);
        napi_set_named_property(env, result, "port", number);
        napi_create_string_utf8(env, key.UTF8String, NAPI_AUTO_LENGTH, &string);
        napi_set_named_property(env, result, "key", string);
        // Where the workspace is, which the guest service is told with its first request.
        napi_create_string_utf8(env, (workspacePath ?: @"").UTF8String, NAPI_AUTO_LENGTH, &string);
        napi_set_named_property(env, result, "workspace", string);
        return result;
    }
}

/// guestState("wait"): called when the guest service waits for its first request. Saves the machine
/// if this start is to; answers "saving" until that is over, then the key the service accepts.
/// guestState("check"): "unusable" when QEMU could not be set going, else "".
/// guestState("saved"): "saved" when there is a saved machine, so that a start is likely to be short.
/// guestState("drop"): the guest has written to its system disk, so a saved machine no longer fits.
napi_value guest_state(napi_env env, napi_callback_info info) {
    @autoreleasepool {
        napi_value arg, result;
        size_t count = 1;
        char action[8] = "";
        napi_get_cb_info(env, info, &count, &arg, NULL, NULL);
        if (count == 1) napi_get_value_string_utf8(env, arg, action, sizeof(action), NULL);
        NSString *answerString = @"";
        if (!strcmp(action, "check")) {
            if (atomic_load(&unusable)) answerString = @"unusable";
        } else if (!strcmp(action, "saved")) {
            NSURL *support = [NSFileManager.defaultManager URLsForDirectory:NSApplicationSupportDirectory inDomains:NSUserDomainMask].firstObject;
            if ([NSFileManager.defaultManager fileExistsAtPath:[support.path stringByAppendingPathComponent:@"linux-machine-state/machine.plist"]]) answerString = @"saved";
        } else if (!strcmp(action, "drop")) {
            // Also while one is being made: the save that is under way ends first, then goes.
            if (copyStateFolder()) dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
                @autoreleasepool {
                    while (atomic_load(&saving) == 2) usleep(50000);
                    atomic_store(&saving, 0);
                    dropState();
                }
            });
        } else {
            int expected = 1;
            if (atomic_compare_exchange_strong(&saving, &expected, 2)) [NSThread detachNewThreadWithBlock:^{ saveState(); }];
            answerString = atomic_load(&saving) == 2 ? @"saving" : (copyResumeKey() ?: @"");
        }
        napi_create_string_utf8(env, answerString.UTF8String, NAPI_AUTO_LENGTH, &result);
        return result;
    }
}
