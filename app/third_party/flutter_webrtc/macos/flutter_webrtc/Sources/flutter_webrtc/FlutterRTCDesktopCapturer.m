#import "FlutterRTCDesktopCapturer.h"

#if TARGET_OS_IPHONE
#import <ReplayKit/ReplayKit.h>
#import <UIKit/UIKit.h>
#import "FlutterBroadcastScreenCapturer.h"
#import "FlutterRPScreenRecorder.h"
#endif

#import "VideoProcessingAdapter.h"
#import "LocalVideoTrack.h"
#if TARGET_OS_OSX
#import "FlutterScreenCaptureKitCapturer.h"
#endif

// Fogata: what WebRTC.framework's RTCVideoSource answers once Fogata's Apple patch 7
// is in (tools/webrtc/patches/apple): every connection that sends the screen at one
// size shares one encoder of it (FOGATA.md, "One encode of a shared screen"). Asked
// with respondsToSelector:, so this builds and runs with a framework without it.
@protocol FogataSharedEncodeSource
- (void)enableFogataSharedEncode;
@end

#if TARGET_OS_OSX
RTCDesktopMediaList* _screen = nil;
RTCDesktopMediaList* _window = nil;
NSArray<RTCDesktopSource*>* _captureSources;

// Fogata: the queue that ends capturers and lists: the end of either waits for its own
// thread, which may be busy for seconds.
static dispatch_queue_t captureStops(void) {
  static dispatch_queue_t stops;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    stops = dispatch_queue_create("fogata.capture-stop", DISPATCH_QUEUE_SERIAL);
  });
  return stops;
}
// Fogata: the ScreenCaptureKit captures running, by their track's id, to give their last
// frame again (refreshScreenTrack:). Used on the main thread.
NSMutableDictionary<NSString*, FlutterScreenCaptureKitCapturer*>* _refreshable = nil;
#endif

@implementation FlutterWebRTCPlugin (DesktopCapturer)

- (void)getDisplayMedia:(NSDictionary*)constraints result:(FlutterResult)result {
  NSString* mediaStreamId = [[NSUUID UUID] UUIDString];
  RTCMediaStream* mediaStream = [self.peerConnectionFactory mediaStreamWithStreamId:mediaStreamId];
  RTCVideoSource* videoSource = [self.peerConnectionFactory videoSourceForScreenCast:YES];
  // Fogata: one track per source, as the shared encode wants.
  if ([videoSource respondsToSelector:@selector(enableFogataSharedEncode)]) {
    [(id<FogataSharedEncodeSource>)videoSource enableFogataSharedEncode];
  }
  NSString* trackUUID = [[NSUUID UUID] UUIDString];
  VideoProcessingAdapter *videoProcessingAdapter = [[VideoProcessingAdapter alloc] initWithRTCVideoSource:videoSource];
  
#if TARGET_OS_IPHONE
  BOOL useBroadcastExtension = false;
  BOOL presentBroadcastPicker = false;

  id videoConstraints = constraints[@"video"];
  if ([videoConstraints isKindOfClass:[NSDictionary class]]) {
    // constraints.video.deviceId
    useBroadcastExtension =
        [((NSDictionary*)videoConstraints)[@"deviceId"] hasPrefix:@"broadcast"];
    presentBroadcastPicker =
        useBroadcastExtension &&
        ![((NSDictionary*)videoConstraints)[@"deviceId"] hasSuffix:@"-manual"];
  }

  id screenCapturer;

  if (useBroadcastExtension) {
    screenCapturer = [[FlutterBroadcastScreenCapturer alloc] initWithDelegate:videoProcessingAdapter];
  } else {
    screenCapturer = [[FlutterRPScreenRecorder alloc] initWithDelegate:[videoProcessingAdapter source]];
  }

  [screenCapturer startCapture];
  NSLog(@"start %@ capture", useBroadcastExtension ? @"broadcast" : @"replykit");

  self.videoCapturerStopHandlers[trackUUID] = ^(CompletionHandler handler) {
    NSLog(@"stop %@ capture, trackID %@", useBroadcastExtension ? @"broadcast" : @"replykit",
          trackUUID);
    [screenCapturer stopCaptureWithCompletionHandler:handler];
  };

  if (presentBroadcastPicker) {
    NSString* extension =
        [[[NSBundle mainBundle] infoDictionary] valueForKey:kRTCScreenSharingExtension];

    RPSystemBroadcastPickerView* picker = [[RPSystemBroadcastPickerView alloc] init];
    picker.showsMicrophoneButton = false;
    if (extension) {
      picker.preferredExtension = extension;
    } else {
      NSLog(@"Not able to find the %@ key", kRTCScreenSharingExtension);
    }
    UIButton* button = nil;
    for (UIView* subview in picker.subviews) {
      if ([subview isKindOfClass:[UIButton class]]) {
        button = (UIButton*)subview;
        break;
      }
    }

    if (button != nil) {
      [button sendActionsForControlEvents:UIControlEventTouchUpInside];
    } else {
      NSLog(@"Unable to find button in RPSystemBroadcastPickerView");
    }
  }
#endif

#if TARGET_OS_OSX
  /* example for constraints:
      {
          'audio': false,
          'video": {
              'deviceId':  {'exact': sourceId},
              'mandatory': {
                  'frameRate': 30.0
              },
          }
      }
  */
  NSString* sourceId = nil;
  BOOL useDefaultScreen = NO;
  NSInteger fps = 30;
  id videoConstraints = constraints[@"video"];
  if ([videoConstraints isKindOfClass:[NSNumber class]] && [videoConstraints boolValue] == YES) {
    useDefaultScreen = YES;
  } else if ([videoConstraints isKindOfClass:[NSDictionary class]]) {
    NSDictionary* deviceId = videoConstraints[@"deviceId"];
    if (deviceId != nil && [deviceId isKindOfClass:[NSDictionary class]]) {
      if (deviceId[@"exact"] != nil) {
        sourceId = deviceId[@"exact"];
        if (sourceId == nil) {
          result(@{@"error" : @"No deviceId.exact found"});
          return;
        }
      }
    } else {
      // fall back to default screen if no deviceId is specified
      useDefaultScreen = YES;
    }
    id mandatory = videoConstraints[@"mandatory"];
    if (mandatory != nil && [mandatory isKindOfClass:[NSDictionary class]]) {
      id frameRate = mandatory[@"frameRate"];
      if (frameRate != nil && [frameRate isKindOfClass:[NSNumber class]]) {
        fps = [frameRate integerValue];
      }
    }
  }
  RTCDesktopCapturer* desktopCapturer;
  FlutterScreenCaptureKitCapturer* screenCaptureKitCapturer = nil;
  RTCDesktopSource* source = nil;
  BOOL useScreenCaptureKit = NO;
  BOOL captureWindow = NO;

  if (useDefaultScreen) {
    useScreenCaptureKit = YES;
  } else {
    source = [self getSourceById:sourceId];
    if (source == nil) {
      result(@{@"error" : [NSString stringWithFormat:@"No source found for id: %@", sourceId]});
      return;
    }
    if (source.sourceType == RTCDesktopSourceTypeScreen) {
      useScreenCaptureKit = YES;
    } else if (@available(macOS 13.0, *)) {
      // Fogata: a window through ScreenCaptureKit too. The WebRTC capturer takes one
      // still picture after another, and on recent macOS gave about 5 a second.
      useScreenCaptureKit = YES;
      captureWindow = YES;
    } else {
      desktopCapturer = [[RTCDesktopCapturer alloc] initWithSource:source
                                                          delegate:self
                                                   captureDelegate:videoProcessingAdapter];
    }
  }
  if (useScreenCaptureKit) {
    // ScreenCaptureKit can create a live track without delivering frames on
    // macOS Monterey. Use the legacy WebRTC capturer on macOS 12.x.
    if (@available(macOS 13.0, *)) {
      // Fogata: started below, once the track exists.
      screenCaptureKitCapturer =
          [[FlutterScreenCaptureKitCapturer alloc] initWithDelegate:videoProcessingAdapter];
    } else {
      NSLog(@"ScreenCaptureKit unavailable or unsupported, falling back to RTCDesktopCapturer");
      // Fogata: the screen picked, where one was; the package took the default screen for any
      // (audit 21-Dec, NA204).
      desktopCapturer =
          source != nil
              ? [[RTCDesktopCapturer alloc] initWithSource:source
                                                  delegate:self
                                           captureDelegate:videoProcessingAdapter]
              : [[RTCDesktopCapturer alloc] initWithDefaultScreen:self
                                                  captureDelegate:videoProcessingAdapter];
    }
  }

  if (screenCaptureKitCapturer == nil) {
    // Fogata: a capturer that cannot start (WebRTC made none for the source, or the window
    // has closed) gives no stream, rather than one that never has a picture, as on Linux
    // and Windows.
    if (![desktopCapturer startCaptureWithFPS:fps]) {
      NSLog(@"desktop capture did not start: sourceId: %@", sourceId);
      result([FlutterError errorWithCode:@"getDisplayMedia"
                                 message:@"the screen or window could not be captured"
                                 details:nil]);
      return;
    }
    NSLog(@"start desktop capture: sourceId: %@, type: %@, fps: %lu", sourceId,
          source.sourceType == RTCDesktopSourceTypeScreen ? @"screen" : @"window", fps);

    // Fogata: the stop's own hold, let go of on the queue that stops it (below).
    __block RTCDesktopCapturer* stopping = desktopCapturer;
    self.videoCapturerStopHandlers[trackUUID] = ^(CompletionHandler handler) {
      NSLog(@"stop desktop capture: sourceId: %@, type: %@, trackID %@", sourceId,
            source.sourceType == RTCDesktopSourceTypeScreen ? @"screen" : @"window", trackUUID);
      // Fogata: stopped off the main thread, on a queue that only stops captures, so it
      // stops at once: stopping WebRTC's desktop capturer waits for its capture thread
      // (seconds on a loaded computer), and the window froze meanwhile. The capturer is
      // let go of there too, as its end waits for that thread as well. Told on the main
      // thread once stopped, as ScreenCaptureKit's and the camera's stops are told late.
      dispatch_async(captureStops(), ^{
        [stopping stopCapture];
        stopping = nil;
        dispatch_async(dispatch_get_main_queue(), ^{
          handler();
        });
      });
    };
  } else {
    self.videoCapturerStopHandlers[trackUUID] = ^(CompletionHandler handler) {
      NSLog(@"stop screencapturekit capture: trackID %@", trackUUID);
      [_refreshable removeObjectForKey:trackUUID];
      [screenCaptureKitCapturer stopCaptureWithCompletion:handler];
    };
  }
#endif

  RTCVideoTrack* videoTrack = [self.peerConnectionFactory videoTrackWithSource:videoSource
                                                                       trackId:trackUUID];
  [mediaStream addVideoTrack:videoTrack];

  LocalVideoTrack *localVideoTrack = [[LocalVideoTrack alloc] initWithTrack:videoTrack videoProcessing:videoProcessingAdapter];

  [self.localTracks setObject:localVideoTrack forKey:trackUUID];

  NSMutableArray* audioTracks = [NSMutableArray array];
  NSMutableArray* videoTracks = [NSMutableArray array];

  for (RTCVideoTrack* track in mediaStream.videoTracks) {
    [videoTracks addObject:@{
      @"id" : track.trackId,
      @"kind" : track.kind,
      @"label" : track.trackId,
      @"enabled" : @(track.isEnabled),
      @"remote" : @(YES),
      @"readyState" : @"live"
    }];
  }

  self.localStreams[mediaStreamId] = mediaStream;
  NSDictionary* answer =
      @{@"streamId" : mediaStreamId, @"audioTracks" : audioTracks, @"videoTracks" : videoTracks};
#if TARGET_OS_OSX
  if (screenCaptureKitCapturer != nil) {
    // Fogata: answered once ScreenCaptureKit runs, or with its error (the screen
    // recording permission refused, the window already gone), never with a live track
    // that gets no frames. A capture that ends by itself afterwards (the shared window
    // closed, the system's own "stop sharing") ends the track: mediaStreamTrackEnded.
    __weak FlutterWebRTCPlugin* weakSelf = self;
    screenCaptureKitCapturer.onEnded = ^{
      dispatch_async(dispatch_get_main_queue(), ^{
        FlutterWebRTCPlugin* strongSelf = weakSelf;
        if (strongSelf == nil || strongSelf.localTracks[trackUUID] == nil) return;
        postEvent(strongSelf.eventSink,
                  @{@"event" : @"mediaStreamTrackEnded", @"trackId" : trackUUID});
      });
    };
    [screenCaptureKitCapturer startCaptureWithFPS:fps
                                         sourceId:sourceId
                                           window:captureWindow
                                        onStarted:^(NSError* _Nullable error) {
      dispatch_async(dispatch_get_main_queue(), ^{
        if (error == nil) {
          NSLog(@"start screencapturekit capture: for  sourceId: %@, fps: %ld", sourceId,
                (long)fps);
          // Fogata: unless it was stopped meanwhile.
          FlutterWebRTCPlugin* strongSelf = weakSelf;
          if (strongSelf != nil && strongSelf.videoCapturerStopHandlers[trackUUID] != nil) {
            if (_refreshable == nil) _refreshable = [NSMutableDictionary dictionary];
            _refreshable[trackUUID] = screenCaptureKitCapturer;
          }
          result(answer);
          return;
        }
        NSLog(@"ScreenCaptureKit start failed: %@", error);
        FlutterWebRTCPlugin* strongSelf = weakSelf;
        if (strongSelf != nil) {
          [strongSelf.localTracks removeObjectForKey:trackUUID];
          [strongSelf.localStreams removeObjectForKey:mediaStreamId];
          [strongSelf.videoCapturerStopHandlers removeObjectForKey:trackUUID];
        }
        [screenCaptureKitCapturer stopCaptureWithCompletion:^{
        }];
        result([FlutterError errorWithCode:@"getDisplayMedia"
                                   message:error.localizedDescription
                                   details:nil]);
      });
    }];
    return;
  }
#endif
  result(answer);
}

- (BOOL)refreshScreenTrack:(NSString*)trackId {
#if TARGET_OS_OSX
  FlutterScreenCaptureKitCapturer* capturer = _refreshable[trackId];
  return capturer != nil && [capturer refreshFrame];
#else
  return NO;
#endif
}

- (void)getDesktopSources:(NSDictionary*)argsMap result:(FlutterResult)result {
#if TARGET_OS_OSX
  NSLog(@"getDesktopSources");

  NSArray* types = [argsMap objectForKey:@"types"];
  if (types == nil) {
    result([FlutterError errorWithCode:@"ERROR" message:@"types is required" details:nil]);
    return;
  }

  if (![self buildDesktopSourcesListWithTypes:types forceReload:YES result:result]) {
    NSLog(@"getDesktopSources failed.");
    return;
  }

  // Fogata: Fogata's own windows are not offered. Shared, the call's tiles would show the
  // share inside itself, again and again. A window's source id is its window number.
  NSMutableSet<NSString*>* own = [NSMutableSet set];
  for (NSWindow* window in NSApp.windows) {
    [own addObject:[NSString stringWithFormat:@"%ld", (long)window.windowNumber]];
  }

  NSMutableArray* sources = [NSMutableArray array];
  NSEnumerator* enumerator = [_captureSources objectEnumerator];
  RTCDesktopSource* object;
  while ((object = enumerator.nextObject) != nil) {
    if (object.sourceType == RTCDesktopSourceTypeWindow && [own containsObject:object.sourceId]) {
      continue;
    }
    /*NSData *data = nil;
    if([object thumbnail]) {
        data = [[NSData alloc] init];
        NSImage *resizedImg = [self resizeImage:[object thumbnail] forSize:NSMakeSize(320, 180)];
        data = [resizedImg TIFFRepresentation];
    }*/
    [sources addObject:@{
      @"id" : object.sourceId,
      @"name" : object.name,
      @"thumbnailSize" : @{@"width" : @0, @"height" : @0},
      @"type" : object.sourceType == RTCDesktopSourceTypeScreen ? @"screen" : @"window",
      //@"thumbnail": data,
    }];
  }
  result(@{@"sources" : sources});
#else
  result([FlutterError errorWithCode:@"ERROR" message:@"Not supported on iOS" details:nil]);
#endif
}

// Fogata: lets go of the lists and of the pictures of every window in them, once nothing is
// shared from them (audit 21-Dec, NA219). The sources go first, here: only then is nothing on
// this thread asking a list for a picture as it ends, on a queue that may wait for it (the
// window froze meanwhile; audit 22-Dec, M7).
- (void)fogataForgetSources {
  _captureSources = nil;
  __block RTCDesktopMediaList* screen = _screen;
  __block RTCDesktopMediaList* window = _window;
  _screen = nil;
  _window = nil;
  if (screen == nil && window == nil) {
    return;
  }
  dispatch_async(captureStops(), ^{
    screen = nil;
    window = nil;
  });
}

- (void)getDesktopSourceThumbnail:(NSDictionary*)argsMap result:(FlutterResult)result {
#if TARGET_OS_OSX
  NSLog(@"getDesktopSourceThumbnail");
  NSString* sourceId = argsMap[@"sourceId"];
  RTCDesktopSource* object = [self getSourceById:sourceId];
  if (object == nil) {
    result(@{@"error" : @"No source found"});
    return;
  }
  NSImage* image = [object UpdateThumbnail];
  if (image != nil) {
    NSImage* resizedImg = [self resizeImage:image forSize:NSMakeSize(320, 180)];
    NSData* data = [resizedImg TIFFRepresentation];
    result(data);
  } else {
    result(@{@"error" : @"No thumbnail found"});
  }

#else
  result([FlutterError errorWithCode:@"ERROR" message:@"Not supported on iOS" details:nil]);
#endif
}

- (void)updateDesktopSources:(NSDictionary*)argsMap result:(FlutterResult)result {
#if TARGET_OS_OSX
  NSLog(@"updateDesktopSources");
  NSArray* types = [argsMap objectForKey:@"types"];
  if (types == nil) {
    result([FlutterError errorWithCode:@"ERROR" message:@"types is required" details:nil]);
    return;
  }
  if (![self buildDesktopSourcesListWithTypes:types forceReload:NO result:result]) {
    NSLog(@"updateDesktopSources failed.");
    return;
  }
  result(@{@"result" : @YES});
#else
  result([FlutterError errorWithCode:@"ERROR" message:@"Not supported on iOS" details:nil]);
#endif
}

#if TARGET_OS_OSX
- (NSImage*)resizeImage:(NSImage*)sourceImage forSize:(CGSize)targetSize {
  CGSize imageSize = sourceImage.size;
  CGFloat width = imageSize.width;
  CGFloat height = imageSize.height;
  CGFloat targetWidth = targetSize.width;
  CGFloat targetHeight = targetSize.height;
  CGFloat scaleFactor = 0.0;
  CGFloat scaledWidth = targetWidth;
  CGFloat scaledHeight = targetHeight;
  CGPoint thumbnailPoint = CGPointMake(0.0, 0.0);

  if (CGSizeEqualToSize(imageSize, targetSize) == NO) {
    CGFloat widthFactor = targetWidth / width;
    CGFloat heightFactor = targetHeight / height;

    // scale to fit the longer
    scaleFactor = (widthFactor > heightFactor) ? widthFactor : heightFactor;
    scaledWidth = ceil(width * scaleFactor);
    scaledHeight = ceil(height * scaleFactor);

    // center the image
    if (widthFactor > heightFactor) {
      thumbnailPoint.y = (targetHeight - scaledHeight) * 0.5;
    } else if (widthFactor < heightFactor) {
      thumbnailPoint.x = (targetWidth - scaledWidth) * 0.5;
    }
  }

  NSImage* newImage = [[NSImage alloc] initWithSize:NSMakeSize(scaledWidth, scaledHeight)];
  CGRect thumbnailRect = {thumbnailPoint, {scaledWidth, scaledHeight}};
  NSRect imageRect = NSMakeRect(0.0, 0.0, width, height);

  [newImage lockFocus];
    [sourceImage drawInRect:thumbnailRect fromRect:imageRect operation:NSCompositingOperationCopy fraction:1.0];
  [newImage unlockFocus];

  return newImage;
}

- (RTCDesktopSource*)getSourceById:(NSString*)sourceId {
  NSEnumerator* enumerator = [_captureSources objectEnumerator];
  RTCDesktopSource* object;
  while ((object = enumerator.nextObject) != nil) {
    if ([sourceId isEqualToString:object.sourceId]) {
      return object;
    }
  }
  return nil;
}

- (BOOL)buildDesktopSourcesListWithTypes:(NSArray*)types
                             forceReload:(BOOL)forceReload
                                  result:(FlutterResult)result {
  BOOL captureWindow = NO;
  BOOL captureScreen = NO;
  _captureSources = [NSMutableArray array];

  NSEnumerator* typesEnumerator = [types objectEnumerator];
  NSString* type;
  while ((type = typesEnumerator.nextObject) != nil) {
    if ([type isEqualToString:@"screen"]) {
      captureScreen = YES;
    } else if ([type isEqualToString:@"window"]) {
      captureWindow = YES;
    } else {
      result([FlutterError errorWithCode:@"ERROR" message:@"Invalid type" details:nil]);
      return NO;
    }
  }

  if (!captureWindow && !captureScreen) {
    result([FlutterError errorWithCode:@"ERROR"
                               message:@"At least one type is required"
                               details:nil]);
    return NO;
  }

  if (forceReload) {
    [self fogataForgetSources];
    _captureSources = [NSMutableArray array];
  }

  if (captureWindow) {
    if (!_window)
      _window = [[RTCDesktopMediaList alloc] initWithType:RTCDesktopSourceTypeWindow delegate:self];
    [_window UpdateSourceList:forceReload updateAllThumbnails:YES];
    NSArray<RTCDesktopSource*>* sources = [_window getSources];
    _captureSources = [_captureSources arrayByAddingObjectsFromArray:sources];
  }
  if (captureScreen) {
    if (!_screen)
      _screen = [[RTCDesktopMediaList alloc] initWithType:RTCDesktopSourceTypeScreen delegate:self];
    [_screen UpdateSourceList:forceReload updateAllThumbnails:YES];
    NSArray<RTCDesktopSource*>* sources = [_screen getSources];
    _captureSources = [_captureSources arrayByAddingObjectsFromArray:sources];
  }
  NSLog(@"captureSources: %lu", [_captureSources count]);
  return YES;
}

#pragma mark - RTCDesktopMediaListDelegate delegate

#pragma clang diagnostic ignored "-Wobjc-protocol-method-implementation"
- (void)didDesktopSourceAdded:(RTC_OBJC_TYPE(RTCDesktopSource) *)source {
  // NSLog(@"didDesktopSourceAdded: %@, id %@", source.name, source.sourceId);
  if (self.eventSink) {
    NSImage* image = [source UpdateThumbnail];
    NSData* data = [[NSData alloc] init];
    if (image != nil) {
      NSImage* resizedImg = [self resizeImage:image forSize:NSMakeSize(320, 180)];
      data = [resizedImg TIFFRepresentation];
    }
    postEvent(self.eventSink, @{
      @"event" : @"desktopSourceAdded",
      @"id" : source.sourceId,
      @"name" : source.name,
      @"thumbnailSize" : @{@"width" : @0, @"height" : @0},
      @"type" : source.sourceType == RTCDesktopSourceTypeScreen ? @"screen" : @"window",
      @"thumbnail" : data
    });
  }
}

#pragma clang diagnostic ignored "-Wobjc-protocol-method-implementation"
- (void)didDesktopSourceRemoved:(RTC_OBJC_TYPE(RTCDesktopSource) *)source {
  // NSLog(@"didDesktopSourceRemoved: %@, id %@", source.name, source.sourceId);
  if (self.eventSink) {
    postEvent(self.eventSink, @{
      @"event" : @"desktopSourceRemoved",
      @"id" : source.sourceId,
    });
  }
}

#pragma clang diagnostic ignored "-Wobjc-protocol-method-implementation"
- (void)didDesktopSourceNameChanged:(RTC_OBJC_TYPE(RTCDesktopSource) *)source {
  // NSLog(@"didDesktopSourceNameChanged: %@, id %@", source.name, source.sourceId);
  if (self.eventSink) {
    postEvent(self.eventSink, @{
      @"event" : @"desktopSourceNameChanged",
      @"id" : source.sourceId,
      @"name" : source.name,
    });
  }
}

#pragma clang diagnostic ignored "-Wobjc-protocol-method-implementation"
- (void)didDesktopSourceThumbnailChanged:(RTC_OBJC_TYPE(RTCDesktopSource) *)source {
  // NSLog(@"didDesktopSourceThumbnailChanged: %@, id %@", source.name, source.sourceId);
  if (self.eventSink) {
    NSImage* resizedImg = [self resizeImage:[source thumbnail] forSize:NSMakeSize(320, 180)];
    NSData* data = [resizedImg TIFFRepresentation];
    postEvent(self.eventSink, @{
      @"event" : @"desktopSourceThumbnailChanged",
      @"id" : source.sourceId,
      @"thumbnail" : data
    });
  }
}

#pragma mark - RTCDesktopCapturerDelegate delegate

- (void)didSourceCaptureStart:(RTCDesktopCapturer*)capturer {
  NSLog(@"didSourceCaptureStart");
}

- (void)didSourceCapturePaused:(RTCDesktopCapturer*)capturer {
  NSLog(@"didSourceCapturePaused");
}

- (void)didSourceCaptureStop:(RTCDesktopCapturer*)capturer {
  NSLog(@"didSourceCaptureStop");
}

- (void)didSourceCaptureError:(RTCDesktopCapturer*)capturer {
  NSLog(@"didSourceCaptureError");
}

#endif

@end
