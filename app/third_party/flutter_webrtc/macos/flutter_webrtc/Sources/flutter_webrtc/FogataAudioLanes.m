#import "FogataAudioLanes.h"

#include <stdlib.h>
#include <unistd.h>

// A call that waits: what it names, and what runs it again.
@interface FogataParkedCall : NSObject
@property(nonatomic, copy) NSSet<NSString*>* names;
@property(nonatomic, copy) dispatch_block_t run;
@end

@implementation FogataParkedCall
@end

@implementation FogataAudioLanes {
  dispatch_queue_t _opens;
  dispatch_queue_t _releases;
  dispatch_queue_t _senders;
  dispatch_queue_t _stats;
  // The test gate: the jobs held, and the file that lets them through.
  NSSet<NSString*>* _stalled;
  NSString* _stallRelease;
  // Main thread only.
  NSCountedSet<NSString*>* _held;
  NSMutableArray<FogataParkedCall*>* _waiting;
  // Set while a waiting call runs again: it was found free of what the calls before it
  // name, and of what is held.
  BOOL _admitting;
  BOOL _replaying;
}

- (instancetype)init {
  self = [super init];
  if (self) {
    _opens = dispatch_queue_create("fogata.audio-open", DISPATCH_QUEUE_SERIAL);
    _releases = dispatch_queue_create("fogata.audio-release", DISPATCH_QUEUE_SERIAL);
    _senders = dispatch_queue_create("fogata.audio-senders", DISPATCH_QUEUE_SERIAL);
    _stats = dispatch_queue_create("fogata.stats", DISPATCH_QUEUE_SERIAL);
    _held = [NSCountedSet new];
    _waiting = [NSMutableArray new];
#ifndef FOGATA_NO_TEST_HOOKS
    const char* names = getenv("FOGATA_TEST_STALL");
    const char* release = getenv("FOGATA_TEST_STALL_RELEASE");
    if (names != NULL && names[0] != '\0') {
      if (release == NULL || release[0] == '\0') {
        NSLog(@"Fogata: FOGATA_TEST_STALL without FOGATA_TEST_STALL_RELEASE: no call is held");
      } else {
        NSMutableSet* stalled = [NSMutableSet new];
        for (NSString* name in [@(names) componentsSeparatedByString:@","]) {
          if (name.length > 0) [stalled addObject:name];
        }
        _stalled = stalled;
        _stallRelease = @(release);
      }
    }
#endif
  }
  return self;
}

// Holds the job `name` until the test gate's file exists, if the gate names it.
- (void)gate:(NSString*)name {
  if (_stallRelease == nil || ![_stalled containsObject:name]) return;
  NSFileManager* files = [NSFileManager defaultManager];
  while (![files fileExistsAtPath:_stallRelease]) {
    usleep(20 * 1000);
  }
}

- (void)open:(NSString*)name job:(dispatch_block_t)job {
  dispatch_async(_opens, ^{
    [self gate:name];
    job();
  });
}

- (void)release:(NSString*)name job:(dispatch_block_t)job {
  dispatch_async(_releases, ^{
    [self gate:name];
    job();
  });
}

- (void)senders:(NSString*)name job:(dispatch_block_t)job {
  dispatch_async(_senders, ^{
    [self gate:name];
    job();
  });
}

- (void)stats:(NSString*)name job:(dispatch_block_t)job {
  dispatch_async(_stats, ^{
    [self gate:name];
    job();
  });
}

- (void)letGoOf:(NSMutableArray*)kept {
  dispatch_async(_releases, ^{
    @autoreleasepool {
      [kept removeAllObjects];
    }
  });
}

- (void)hold:(NSArray<NSString*>*)names {
  for (NSString* name in names) [_held addObject:name];
}

- (void)giveBack:(NSArray<NSString*>*)names {
  for (NSString* name in names) [_held removeObject:name];
  [self replay];
}

- (BOOL)park:(dispatch_block_t)run names:(NSArray<NSString*>*)names {
  if (names.count == 0) return NO;
  NSSet<NSString*>* asked = [NSSet setWithArray:names];
  BOOL wait = NO;
  for (NSString* name in asked) {
    if ([_held countForObject:name] > 0) wait = YES;
  }
  if (!wait && !_admitting) {
    for (FogataParkedCall* call in _waiting) {
      if ([call.names intersectsSet:asked]) wait = YES;
    }
  }
  if (!wait) return NO;
  FogataParkedCall* call = [FogataParkedCall new];
  call.names = asked;
  call.run = run;
  [_waiting addObject:call];
  return YES;
}

- (NSUInteger)parked {
  return _waiting.count;
}

// Runs again, in the order asked, every waiting call that need not wait any more: one
// naming nothing held and nothing a call before it, still waiting, names. A call run
// again can hold what a later one names, so the list is read anew after each.
- (void)replay {
  if (_replaying) return;
  _replaying = YES;
  BOOL ran = YES;
  while (ran) {
    ran = NO;
    NSMutableSet<NSString*>* blocked = [NSMutableSet new];
    for (NSString* name in _held) [blocked addObject:name];
    for (NSUInteger i = 0; i < _waiting.count; i++) {
      FogataParkedCall* call = _waiting[i];
      if ([call.names intersectsSet:blocked]) {
        [blocked unionSet:call.names];
        continue;
      }
      [_waiting removeObjectAtIndex:i];
      _admitting = YES;
      call.run();
      _admitting = NO;
      ran = YES;
      break;
    }
  }
  _replaying = NO;
}

@end
