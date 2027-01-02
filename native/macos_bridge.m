// Native macOS bridge for YAScreenClipper.
//
// Zero external runtime dependencies: links only Apple system frameworks.
//
// - Screen capture: ScreenCaptureKit (SCStream, NV12 BT.709, NO sharpening)
// - Video encode:   VideoToolbox hardware H.264 / HEVC (Apple Silicon / Intel)
// - Audio capture:  SCStream system audio (+ macOS 15+ mic) -> AudioConverter AAC-LC
// - MP4 muxing:     AVAssetWriter pass-through (Annex-B -> AVCC/HVCC, no re-encode)
// - Library/Trim:   AVURLAsset / AVAssetImageGenerator / AVAssetExportPassthrough
// - Window / OS:    AppKit NSWindow, NSWorkspace, IOKit power, Mach VM stats

#import <Foundation/Foundation.h>
#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreVideo/CoreVideo.h>
#import <CoreMedia/CoreMedia.h>
#import <VideoToolbox/VideoToolbox.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <AVFoundation/AVFoundation.h>
#import <AudioToolbox/AudioToolbox.h>
#import <IOKit/ps/IOPowerSources.h>
#import <IOKit/ps/IOPSKeys.h>
#import <Metal/Metal.h>
#include <mach/mach.h>
#include <mach/mach_time.h>
#include <sys/sysctl.h>
#include <string.h>
#include <stdlib.h>

#define HNS_PER_SECOND 10000000LL

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

static void copy_cstr(char *dst, size_t cap, NSString *src) {
    if (!dst || cap == 0) return;
    if (!src) {
        dst[0] = '\0';
        return;
    }
    const char *utf8 = [src UTF8String];
    if (!utf8) {
        dst[0] = '\0';
        return;
    }
    strlcpy(dst, utf8, cap);
}

static void copy_err(char *dst, size_t cap, const char *msg) {
    if (!dst || cap == 0) return;
    strlcpy(dst, msg ? msg : "unknown error", cap);
}

static NSWindow *ns_window_from_view(void *ns_view_ptr) {
    if (!ns_view_ptr) return nil;
    NSView *view = (__bridge NSView *)ns_view_ptr;
    return view.window;
}

static int64_t cmtime_to_hns(CMTime t) {
    if (!CMTIME_IS_VALID(t) || CMTIME_IS_INDEFINITE(t)) return 0;
    double secs = CMTimeGetSeconds(t);
    return (int64_t)(secs * (double)HNS_PER_SECOND);
}

// ---------------------------------------------------------------------------
// Window controls
// ---------------------------------------------------------------------------

void ysc_window_set_topmost(void *ns_view_ptr, int topmost) {
    dispatch_async(dispatch_get_main_queue(), ^{
        NSWindow *win = ns_window_from_view(ns_view_ptr);
        if (!win) return;
        [win setLevel:topmost ? NSFloatingWindowLevel : NSNormalWindowLevel];
    });
}

void ysc_window_hide(void *ns_view_ptr) {
    dispatch_async(dispatch_get_main_queue(), ^{
        NSWindow *win = ns_window_from_view(ns_view_ptr);
        if (!win) return;
        [win orderOut:nil];
    });
}

void ysc_window_show(void *ns_view_ptr) {
    dispatch_async(dispatch_get_main_queue(), ^{
        NSWindow *win = ns_window_from_view(ns_view_ptr);
        if (!win) return;
        if ([win isMiniaturized]) {
            [win deminiaturize:nil];
        }
        [NSApp activateIgnoringOtherApps:YES];
        [win makeKeyAndOrderFront:nil];
    });
}

void ysc_window_set_capture_excluded(void *ns_view_ptr, int excluded) {
    dispatch_async(dispatch_get_main_queue(), ^{
        NSWindow *win = ns_window_from_view(ns_view_ptr);
        if (!win) return;
        [win setSharingType:excluded ? NSWindowSharingNone : NSWindowSharingReadOnly];
    });
}

int ysc_copy_files_to_clipboard(const char **paths_utf8, size_t count, char *err_out, size_t err_cap) {
    if (!paths_utf8 || count == 0) {
        copy_err(err_out, err_cap, "nothing to copy");
        return -1;
    }
    NSMutableArray<NSURL *> *urls = [NSMutableArray arrayWithCapacity:count];
    for (size_t i = 0; i < count; i++) {
        NSString *p = [NSString stringWithUTF8String:paths_utf8[i]];
        if (!p || ![[NSFileManager defaultManager] fileExistsAtPath:p]) {
            copy_err(err_out, err_cap, "clip not found");
            return -1;
        }
        [urls addObject:[NSURL fileURLWithPath:p]];
    }
    NSPasteboard *pb = [NSPasteboard generalPasteboard];
    [pb clearContents];
    if (![pb writeObjects:urls]) {
        copy_err(err_out, err_cap, "NSPasteboard writeObjects failed");
        return -1;
    }
    return 0;
}

// ---------------------------------------------------------------------------
// Foreground app & power / memory telemetry
// ---------------------------------------------------------------------------

int ysc_foreground_app(char *exe_out, size_t exe_cap, int *fills_monitor_out) {
    @autoreleasepool {
        NSRunningApplication *app = [[NSWorkspace sharedWorkspace] frontmostApplication];
        if (!app) return 0;
        NSString *exe = nil;
        if (app.executableURL) {
            exe = [app.executableURL lastPathComponent];
        } else if (app.bundleURL) {
            exe = [[app.bundleURL lastPathComponent] stringByDeletingPathExtension];
        } else {
            exe = app.localizedName;
        }
        if (!exe || exe.length == 0) return 0;
        copy_cstr(exe_out, exe_cap, [exe lowercaseString]);

        int fills = -1; // unknown
        pid_t pid = app.processIdentifier;
        CFArrayRef list = CGWindowListCopyWindowInfo(
            kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
            kCGNullWindowID
        );
        if (list) {
            CGRect mainBounds = CGDisplayBounds(CGMainDisplayID());
            NSArray *windows = CFBridgingRelease(list);
            for (NSDictionary *info in windows) {
                NSNumber *ownerPid = info[(id)kCGWindowOwnerPID];
                NSNumber *layer = info[(id)kCGWindowLayer];
                if (ownerPid.intValue != pid || layer.intValue != 0) continue;
                NSDictionary *bdict = info[(id)kCGWindowBounds];
                CGRect b = CGRectZero;
                if (bdict && CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)bdict, &b)) {
                    if (b.size.width >= mainBounds.size.width - 1.0 &&
                        b.size.height >= mainBounds.size.height - 1.0) {
                        fills = 1;
                        break;
                    } else {
                        fills = 0;
                    }
                }
            }
        }
        if (fills_monitor_out) *fills_monitor_out = fills;
        return 1;
    }
}

int ysc_read_power_state(int *on_battery, int *battery_pct, uint64_t *avail_ram, uint64_t *total_ram) {
    @autoreleasepool {
        int bat = 0;
        int pct = 100;
        CFTypeRef blob = IOPSCopyPowerSourcesInfo();
        if (blob) {
            CFArrayRef list = IOPSCopyPowerSourcesList(blob);
            if (list) {
                CFIndex count = CFArrayGetCount(list);
                for (CFIndex i = 0; i < count; i++) {
                    CFTypeRef ps = CFArrayGetValueAtIndex(list, i);
                    CFDictionaryRef desc = IOPSGetPowerSourceDescription(blob, ps);
                    if (!desc) continue;
                    CFStringRef state = CFDictionaryGetValue(desc, CFSTR(kIOPSPowerSourceStateKey));
                    if (state && CFStringCompare(state, CFSTR(kIOPSBatteryPowerValue), 0) == kCFCompareEqualTo) {
                        bat = 1;
                    }
                    CFNumberRef cur = CFDictionaryGetValue(desc, CFSTR(kIOPSCurrentCapacityKey));
                    CFNumberRef max = CFDictionaryGetValue(desc, CFSTR(kIOPSMaxCapacityKey));
                    int cur_v = 0, max_v = 0;
                    if (cur && max &&
                        CFNumberGetValue(cur, kCFNumberIntType, &cur_v) &&
                        CFNumberGetValue(max, kCFNumberIntType, &max_v) &&
                        max_v > 0) {
                        pct = (cur_v * 100) / max_v;
                        if (pct < 0) pct = 0;
                        if (pct > 100) pct = 100;
                    }
                }
                CFRelease(list);
            }
            CFRelease(blob);
        }

        uint64_t total = 0;
        size_t len = sizeof(total);
        sysctlbyname("hw.memsize", &total, &len, NULL, 0);

        uint64_t avail = total / 2;
        vm_size_t page_size = 0;
        host_page_size(mach_host_self(), &page_size);
        vm_statistics64_data_t vm_stat;
        mach_msg_type_number_t count = HOST_VM_INFO64_COUNT;
        if (host_statistics64(mach_host_self(), HOST_VM_INFO64, (host_info64_t)&vm_stat, &count) == KERN_SUCCESS) {
            uint64_t free_pages = (uint64_t)vm_stat.free_count + (uint64_t)vm_stat.inactive_count + (uint64_t)vm_stat.speculative_count;
            avail = free_pages * (uint64_t)page_size;
        }

        if (on_battery) *on_battery = bat;
        if (battery_pct) *battery_pct = pct;
        if (avail_ram) *avail_ram = avail;
        if (total_ram) *total_ram = total;
        return 0;
    }
}

void ysc_process_memory(uint64_t *rss_out, uint64_t *private_out) {
    struct mach_task_basic_info info;
    mach_msg_type_number_t count = MACH_TASK_BASIC_INFO_COUNT;
    kern_return_t kr = task_info(mach_task_self(), MACH_TASK_BASIC_INFO, (task_info_t)&info, &count);
    if (kr == KERN_SUCCESS) {
        if (rss_out) *rss_out = (uint64_t)info.resident_size;
        if (private_out) *private_out = (uint64_t)info.resident_size;
    } else {
        if (rss_out) *rss_out = 0;
        if (private_out) *private_out = 0;
    }
}

// ---------------------------------------------------------------------------
// Monitor enumeration
// ---------------------------------------------------------------------------

typedef struct {
    uint32_t index;
    uint32_t width;
    uint32_t height;
    uint32_t refresh_hz;
    int primary;
    char name[128];
} YscMonitorInfo;

size_t ysc_enumerate_monitors(YscMonitorInfo *out, size_t max_count) {
    if (!out || max_count == 0) return 0;
    uint32_t count = 0;
    if (CGGetActiveDisplayList(0, NULL, &count) != kCGErrorSuccess || count == 0) {
        return 0;
    }
    if (count > 32) count = 32;
    CGDirectDisplayID ids[32];
    if (CGGetActiveDisplayList(count, ids, &count) != kCGErrorSuccess) {
        return 0;
    }
    size_t written = 0;
    for (uint32_t i = 0; i < count && written < max_count; i++) {
        CGDirectDisplayID did = ids[i];
        YscMonitorInfo *m = &out[written];
        memset(m, 0, sizeof(*m));
        m->index = (uint32_t)written;
        m->primary = CGDisplayIsMain(did) ? 1 : 0;
        CGDisplayModeRef mode = CGDisplayCopyDisplayMode(did);
        if (mode) {
            m->width = (uint32_t)CGDisplayModeGetPixelWidth(mode);
            m->height = (uint32_t)CGDisplayModeGetPixelHeight(mode);
            double hz = CGDisplayModeGetRefreshRate(mode);
            m->refresh_hz = hz > 0.0 ? (uint32_t)(hz + 0.5) : 60;
            CGDisplayModeRelease(mode);
        } else {
            m->width = (uint32_t)CGDisplayPixelsWide(did);
            m->height = (uint32_t)CGDisplayPixelsHigh(did);
            m->refresh_hz = 60;
        }
        snprintf(m->name, sizeof(m->name), "Display %u%s", i + 1, m->primary ? " (Primary)" : "");
        written++;
    }
    return written;
}

// ---------------------------------------------------------------------------
// Annex-B helpers
// ---------------------------------------------------------------------------

static void append_start_code(NSMutableData *dst) {
    static const uint8_t sc[4] = {0x00, 0x00, 0x00, 0x01};
    [dst appendBytes:sc length:4];
}

// Extracts parameter sets (SPS/PPS for H.264, VPS/SPS/PPS for HEVC) in Annex-B format.
static NSData *extract_parameter_sets_annexb(CMFormatDescriptionRef fmt, uint8_t codec) {
    if (!fmt) return nil;
    NSMutableData *out = [NSMutableData data];
    size_t count = 0;
    if (codec == 0) {
        if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, 0, NULL, NULL, &count, NULL) != noErr) {
            return nil;
        }
        for (size_t i = 0; i < count; i++) {
            const uint8_t *ptr = NULL;
            size_t size = 0;
            if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, i, &ptr, &size, NULL, NULL) == noErr && ptr && size > 0) {
                append_start_code(out);
                [out appendBytes:ptr length:size];
            }
        }
    } else {
        if (@available(macOS 10.13, *)) {
            if (CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(fmt, 0, NULL, NULL, &count, NULL) != noErr) {
                return nil;
            }
            for (size_t i = 0; i < count; i++) {
                const uint8_t *ptr = NULL;
                size_t size = 0;
                if (CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(fmt, i, &ptr, &size, NULL, NULL) == noErr && ptr && size > 0) {
                    append_start_code(out);
                    [out appendBytes:ptr length:size];
                }
            }
        }
    }
    return out.length > 0 ? out : nil;
}

// Parses Annex-B stream into raw NAL slices (without start codes).
static NSArray<NSData *> *split_annexb_nals(const uint8_t *data, size_t len) {
    NSMutableArray<NSData *> *nals = [NSMutableArray array];
    size_t i = 0;
    size_t nal_start = SIZE_MAX;
    while (i + 3 <= len) {
        size_t sc_len = 0;
        if (data[i] == 0 && data[i + 1] == 0) {
            if (i + 4 <= len && data[i + 2] == 0 && data[i + 3] == 1) {
                sc_len = 4;
            } else if (data[i + 2] == 1) {
                sc_len = 3;
            }
        }
        if (sc_len > 0) {
            if (nal_start != SIZE_MAX && i > nal_start) {
                [nals addObject:[NSData dataWithBytes:data + nal_start length:i - nal_start]];
            }
            i += sc_len;
            nal_start = i;
        } else {
            i++;
        }
    }
    if (nal_start != SIZE_MAX && len > nal_start) {
        [nals addObject:[NSData dataWithBytes:data + nal_start length:len - nal_start]];
    }
    return nals;
}

// ---------------------------------------------------------------------------
// ScreenCaptureKit + VideoToolbox + AudioConverter capture session
// ---------------------------------------------------------------------------

typedef void (*YscVideoPacketFn)(void *ctx, const uint8_t *data, size_t len, int64_t pts_hns, int64_t dur_hns, int keyframe);
typedef void (*YscAudioPacketFn)(void *ctx, const uint8_t *data, size_t len, int64_t pts_hns, int64_t dur_hns);
typedef void (*YscHeaderFn)(void *ctx, uint32_t width, uint32_t height, uint32_t fps, uint32_t bitrate_bps, uint8_t codec, const uint8_t *seq_hdr, size_t seq_len);
typedef void (*YscStatusFn)(void *ctx, int is_error, const char *msg);

@interface YscCaptureSession : NSObject <SCStreamOutput, SCStreamDelegate>
@property (nonatomic, assign) void *ctx;
@property (nonatomic, assign) YscVideoPacketFn onVideo;
@property (nonatomic, assign) YscAudioPacketFn onAudio;
@property (nonatomic, assign) YscHeaderFn onHeader;
@property (nonatomic, assign) YscStatusFn onStatus;
@property (nonatomic, assign) uint32_t width;
@property (nonatomic, assign) uint32_t height;
@property (nonatomic, assign) uint32_t fps;
@property (nonatomic, assign) uint32_t bitrateKbps;
@property (nonatomic, assign) uint8_t codec; // 0 = H.264, 1 = HEVC
@property (nonatomic, assign) uint8_t rateControl; // 0 = CBR, 1 = VBR, 2 = CQ
@property (nonatomic, assign) uint32_t gopSeconds;
@property (nonatomic, assign) uint32_t qualityLevel;
@property (nonatomic, assign) int forceKeyframe;
@property (nonatomic, assign) int headerSent;
@property (nonatomic, assign) int64_t basePtsHns;
@property (nonatomic, assign) int hasBasePts;
@property (nonatomic, assign) uint32_t *gameGainPermille;
@property (nonatomic, assign) uint32_t *micGainPermille;
@property (nonatomic, strong) SCStream *stream;
@property (nonatomic, assign) VTCompressionSessionRef vtSession;
@property (nonatomic, strong) dispatch_queue_t videoQueue;
@property (nonatomic, strong) dispatch_queue_t audioQueue;
@property (nonatomic, assign) AudioConverterRef aacConverter;
@property (nonatomic, strong) NSMutableData *pcmPending;
@property (nonatomic, assign) int64_t audioFedFrames;
@property (nonatomic, assign) int64_t audioBasePtsHns;
@property (nonatomic, assign) int hasAudioBasePts;
@end

typedef struct {
    const float *data;
    UInt32 frames;
    UInt32 consumed;
} AacInputCtx;

static OSStatus aac_input_cb(
    AudioConverterRef converter,
    UInt32 *ioNumberDataPackets,
    AudioBufferList *ioData,
    AudioStreamPacketDescription **outDataPacketDescription,
    void *inUserData
) {
    (void)converter;
    (void)outDataPacketDescription;
    AacInputCtx *ctx = (AacInputCtx *)inUserData;
    UInt32 avail = ctx->frames - ctx->consumed;
    if (avail == 0) {
        *ioNumberDataPackets = 0;
        return -1;
    }
    UInt32 give = avail < *ioNumberDataPackets ? avail : *ioNumberDataPackets;
    ioData->mNumberBuffers = 1;
    ioData->mBuffers[0].mNumberChannels = 2;
    ioData->mBuffers[0].mDataByteSize = give * 2 * sizeof(float);
    ioData->mBuffers[0].mData = (void *)(ctx->data + (size_t)ctx->consumed * 2);
    ctx->consumed += give;
    *ioNumberDataPackets = give;
    return noErr;
}

static void vt_output_callback(
    void *outputCallbackRefCon,
    void *sourceFrameRefCon,
    OSStatus status,
    VTEncodeInfoFlags infoFlags,
    CMSampleBufferRef sampleBuffer
) {
    (void)sourceFrameRefCon;
    (void)infoFlags;
    if (status != noErr || !sampleBuffer || !CMSampleBufferDataIsReady(sampleBuffer)) {
        return;
    }
    YscCaptureSession *self = (__bridge YscCaptureSession *)outputCallbackRefCon;

    int keyframe = 0;
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    if (attachments && CFArrayGetCount(attachments) > 0) {
        CFDictionaryRef dict = CFArrayGetValueAtIndex(attachments, 0);
        CFBooleanRef notSync = CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync);
        keyframe = (notSync == NULL || !CFBooleanGetValue(notSync)) ? 1 : 0;
    } else {
        keyframe = 1;
    }

    CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sampleBuffer);
    NSData *paramSets = extract_parameter_sets_annexb(fmt, self.codec);
    if (!self.headerSent && paramSets && self.onHeader) {
        self.headerSent = 1;
        self.onHeader(
            self.ctx,
            self.width,
            self.height,
            self.fps,
            self.bitrateKbps * 1000,
            self.codec,
            paramSets.bytes,
            paramSets.length
        );
    }

    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sampleBuffer);
    if (!block) return;
    size_t totalLen = 0;
    char *dataPtr = NULL;
    if (CMBlockBufferGetDataPointer(block, 0, NULL, &totalLen, &dataPtr) != noErr || !dataPtr) {
        return;
    }

    NSMutableData *annexb = [NSMutableData dataWithCapacity:totalLen + (paramSets ? paramSets.length : 0) + 64];
    if (keyframe && paramSets) {
        [annexb appendData:paramSets];
    }

    // AVCC / HVCC uses 4-byte big-endian NAL lengths.
    size_t offset = 0;
    while (offset + 4 <= totalLen) {
        uint32_t nalLen = 0;
        memcpy(&nalLen, dataPtr + offset, 4);
        nalLen = CFSwapInt32BigToHost(nalLen);
        offset += 4;
        if (offset + nalLen > totalLen) break;
        append_start_code(annexb);
        [annexb appendBytes:dataPtr + offset length:nalLen];
        offset += nalLen;
    }

    int64_t pts = cmtime_to_hns(CMSampleBufferGetPresentationTimeStamp(sampleBuffer));
    int64_t dur = cmtime_to_hns(CMSampleBufferGetDuration(sampleBuffer));
    if (dur <= 0) {
        dur = HNS_PER_SECOND / (int64_t)(self.fps > 0 ? self.fps : 60);
    }
    if (!self.hasBasePts) {
        self.basePtsHns = pts;
        self.hasBasePts = 1;
    }
    int64_t relPts = pts - self.basePtsHns;
    if (relPts < 0) relPts = 0;

    if (self.onVideo && annexb.length > 0) {
        self.onVideo(self.ctx, annexb.bytes, annexb.length, relPts, dur, keyframe);
    }
}

@implementation YscCaptureSession

- (BOOL)setupEncoderWithHardwareOut:(int *)isHwOut
                        encoderName:(char *)encOut
                             encCap:(size_t)encCap
                              error:(NSString **)errOut {
    CMVideoCodecType codecType = self.codec == 0 ? kCMVideoCodecType_H264 : kCMVideoCodecType_HEVC;
    NSDictionary *spec = @{
        (id)kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: @YES,
    };

    VTCompressionSessionRef session = NULL;
    OSStatus st = VTCompressionSessionCreate(
        kCFAllocatorDefault,
        (int32_t)self.width,
        (int32_t)self.height,
        codecType,
        (__bridge CFDictionaryRef)spec,
        NULL,
        NULL,
        vt_output_callback,
        (__bridge void *)self,
        &session
    );
    if (st != noErr || !session) {
        if (errOut) *errOut = [NSString stringWithFormat:@"VTCompressionSessionCreate failed (%d)", (int)st];
        return NO;
    }

    VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_ExpectedFrameRate, (__bridge CFNumberRef)@(self.fps));
    uint32_t gopFrames = self.fps * (self.gopSeconds > 0 ? self.gopSeconds : 1);
    if (gopFrames < 1) gopFrames = 1;
    VTSessionSetProperty(session, kVTCompressionPropertyKey_MaxKeyFrameInterval, (__bridge CFNumberRef)@(gopFrames));
    VTSessionSetProperty(session, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, (__bridge CFNumberRef)@(self.gopSeconds > 0 ? self.gopSeconds : 1));

    // Clean BT.709 color tagging (matches NV12 limited-range output, no wash-out).
    VTSessionSetProperty(session, kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2);

    if (self.codec == 0) {
        VTSessionSetProperty(session, kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel);
    } else {
        VTSessionSetProperty(session, kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_HEVC_Main_AutoLevel);
    }

    int64_t bps = (int64_t)self.bitrateKbps * 1000LL;
    if (self.rateControl == 2) {
        double q = (double)self.qualityLevel / 100.0;
        if (q < 0.01) q = 0.01;
        if (q > 1.0) q = 1.0;
        VTSessionSetProperty(session, kVTCompressionPropertyKey_Quality, (__bridge CFNumberRef)@(q));
    } else {
        VTSessionSetProperty(session, kVTCompressionPropertyKey_AverageBitRate, (__bridge CFNumberRef)@(bps));
        // Soft ceiling for CBR (1.0x) vs VBR (1.5x).
        double peakFactor = self.rateControl == 0 ? 1.0 : 1.5;
        NSArray *limits = @[@((int64_t)((double)(bps / 8) * peakFactor)), @(1)];
        VTSessionSetProperty(session, kVTCompressionPropertyKey_DataRateLimits, (__bridge CFArrayRef)limits);
    }

    st = VTCompressionSessionPrepareToEncodeFrames(session);
    if (st != noErr) {
        CFRelease(session);
        if (errOut) *errOut = [NSString stringWithFormat:@"VTCompressionSessionPrepare failed (%d)", (int)st];
        return NO;
    }

    CFBooleanRef usingHw = NULL;
    int isHw = 0;
    if (VTSessionCopyProperty(session, kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder, kCFAllocatorDefault, &usingHw) == noErr && usingHw) {
        isHw = CFBooleanGetValue(usingHw) ? 1 : 0;
        CFRelease(usingHw);
    }
    if (isHwOut) *isHwOut = isHw;
    NSString *name = isHw
        ? [NSString stringWithFormat:@"Apple VideoToolbox (%@)", self.codec == 0 ? @"H.264" : @"HEVC"]
        : [NSString stringWithFormat:@"VideoToolbox Software (%@)", self.codec == 0 ? @"H.264" : @"HEVC"];
    copy_cstr(encOut, encCap, name);

    self.vtSession = session;
    return YES;
}

- (BOOL)setupAacEncoder {
    AudioStreamBasicDescription inDesc = {0};
    inDesc.mSampleRate = 48000.0;
    inDesc.mFormatID = kAudioFormatLinearPCM;
    inDesc.mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked;
    inDesc.mFramesPerPacket = 1;
    inDesc.mChannelsPerFrame = 2;
    inDesc.mBitsPerChannel = 32;
    inDesc.mBytesPerFrame = 8;
    inDesc.mBytesPerPacket = 8;

    AudioStreamBasicDescription outDesc = {0};
    outDesc.mSampleRate = 48000.0;
    outDesc.mFormatID = kAudioFormatMPEG4AAC;
    outDesc.mChannelsPerFrame = 2;
    outDesc.mFramesPerPacket = 1024;

    AudioConverterRef conv = NULL;
    OSStatus st = AudioConverterNew(&inDesc, &outDesc, &conv);
    if (st != noErr || !conv) {
        return NO;
    }
    UInt32 bitrate = 192000;
    AudioConverterSetProperty(conv, kAudioConverterEncodeBitRate, sizeof(bitrate), &bitrate);
    self.aacConverter = conv;
    self.pcmPending = [NSMutableData data];
    return YES;
}

- (void)handleAudioSampleBuffer:(CMSampleBufferRef)sampleBuffer {
    if (!self.aacConverter || !self.onAudio) return;
    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sampleBuffer);
    if (!block) return;

    AudioStreamBasicDescription const *asbd = CMAudioFormatDescriptionGetStreamBasicDescription(
        CMSampleBufferGetFormatDescription(sampleBuffer)
    );
    if (!asbd || asbd->mChannelsPerFrame == 0) return;

    if (!self.hasAudioBasePts) {
        self.audioBasePtsHns = cmtime_to_hns(CMSampleBufferGetPresentationTimeStamp(sampleBuffer));
        self.hasAudioBasePts = 1;
    }

    size_t audioBufferListSize = 0;
    CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sampleBuffer, &audioBufferListSize, NULL, 0, NULL, NULL, 0, NULL
    );
    if (audioBufferListSize == 0) return;
    AudioBufferList *abl = (AudioBufferList *)malloc(audioBufferListSize);
    if (!abl) return;
    CMBlockBufferRef retained = NULL;
    OSStatus st = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sampleBuffer, NULL, abl, audioBufferListSize, NULL, NULL, 0, &retained
    );
    if (st == noErr && abl->mNumberBuffers >= 1) {
        float gain = self.gameGainPermille ? (float)(*self.gameGainPermille) * 0.001f : 1.0f;
        BOOL isNonInterleaved = (asbd->mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
        if (isNonInterleaved && abl->mNumberBuffers >= 2) {
            const float *l = (const float *)abl->mBuffers[0].mData;
            const float *r = (const float *)abl->mBuffers[1].mData;
            UInt32 frames = abl->mBuffers[0].mDataByteSize / sizeof(float);
            NSMutableData *interleaved = [NSMutableData dataWithLength:(size_t)frames * 2 * sizeof(float)];
            float *dst = (float *)interleaved.mutableBytes;
            for (UInt32 i = 0; i < frames; i++) {
                float lv = l[i] * gain;
                float rv = r[i] * gain;
                dst[i * 2] = lv > 1.0f ? 1.0f : (lv < -1.0f ? -1.0f : lv);
                dst[i * 2 + 1] = rv > 1.0f ? 1.0f : (rv < -1.0f ? -1.0f : rv);
            }
            [self.pcmPending appendData:interleaved];
        } else if (asbd->mChannelsPerFrame == 2) {
            const float *src = (const float *)abl->mBuffers[0].mData;
            UInt32 samples = abl->mBuffers[0].mDataByteSize / sizeof(float);
            NSMutableData *scaled = [NSMutableData dataWithLength:(size_t)samples * sizeof(float)];
            float *dst = (float *)scaled.mutableBytes;
            for (UInt32 i = 0; i < samples; i++) {
                float v = src[i] * gain;
                dst[i] = v > 1.0f ? 1.0f : (v < -1.0f ? -1.0f : v);
            }
            [self.pcmPending appendData:scaled];
        } else if (asbd->mChannelsPerFrame == 1) {
            const float *src = (const float *)abl->mBuffers[0].mData;
            UInt32 frames = abl->mBuffers[0].mDataByteSize / sizeof(float);
            NSMutableData *stereo = [NSMutableData dataWithLength:(size_t)frames * 2 * sizeof(float)];
            float *dst = (float *)stereo.mutableBytes;
            for (UInt32 i = 0; i < frames; i++) {
                float v = src[i] * gain;
                v = v > 1.0f ? 1.0f : (v < -1.0f ? -1.0f : v);
                dst[i * 2] = v;
                dst[i * 2 + 1] = v;
            }
            [self.pcmPending appendData:stereo];
        }
    }
    if (retained) CFRelease(retained);
    free(abl);

    const size_t frameBytes = 1024 * 2 * sizeof(float);
    uint8_t outBuf[4096];
    int64_t frameDurHns = (1024LL * HNS_PER_SECOND) / 48000LL;
    while (self.pcmPending.length >= frameBytes) {
        AacInputCtx ictx = {
            .data = (const float *)self.pcmPending.bytes,
            .frames = 1024,
            .consumed = 0,
        };
        AudioBufferList outAbl = {0};
        outAbl.mNumberBuffers = 1;
        outAbl.mBuffers[0].mNumberChannels = 2;
        outAbl.mBuffers[0].mDataByteSize = sizeof(outBuf);
        outAbl.mBuffers[0].mData = outBuf;
        UInt32 packets = 1;
        AudioStreamPacketDescription spd = {0};
        OSStatus cst = AudioConverterFillComplexBuffer(
            self.aacConverter, aac_input_cb, &ictx, &packets, &outAbl, &spd
        );
        [self.pcmPending replaceBytesInRange:NSMakeRange(0, frameBytes) withBytes:NULL length:0];
        if ((cst == noErr || cst == -1) && packets == 1 && outAbl.mBuffers[0].mDataByteSize > 0) {
            int64_t pts = self.hasBasePts ? (self.audioBasePtsHns - self.basePtsHns) : 0;
            pts += (self.audioFedFrames * 1024LL * HNS_PER_SECOND) / 48000LL;
            if (pts < 0) pts = 0;
            self.audioFedFrames++;
            self.onAudio(self.ctx, outBuf, outAbl.mBuffers[0].mDataByteSize, pts, frameDurHns);
        } else {
            self.audioFedFrames++;
        }
    }
}

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer ofType:(SCStreamOutputType)type {
    (void)stream;
    if (!CMSampleBufferDataIsReady(sampleBuffer)) return;

    if (type == SCStreamOutputTypeScreen) {
        if (!self.vtSession) return;
        CVImageBufferRef pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer);
        if (!pixelBuffer) return;

        CMTime pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer);
        CMTime dur = CMSampleBufferGetDuration(sampleBuffer);
        if (!CMTIME_IS_VALID(dur) || CMTimeGetSeconds(dur) <= 0) {
            dur = CMTimeMake(1, (int32_t)(self.fps > 0 ? self.fps : 60));
        }
        NSDictionary *frameProps = nil;
        if (self.forceKeyframe) {
            self.forceKeyframe = 0;
            frameProps = @{(id)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES};
        }
        VTCompressionSessionEncodeFrame(
            self.vtSession,
            pixelBuffer,
            pts,
            dur,
            (__bridge CFDictionaryRef)frameProps,
            NULL,
            NULL
        );
    } else {
        if (@available(macOS 13.0, *)) {
            if (type == SCStreamOutputTypeAudio) {
                [self handleAudioSampleBuffer:sampleBuffer];
            }
        }
    }
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream;
    if (error && self.onStatus) {
        self.onStatus(self.ctx, 1, [[error localizedDescription] UTF8String]);
    }
}

@end

void *ysc_capture_start(
    uint32_t monitor_index,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    uint32_t bitrate_kbps,
    uint8_t codec,
    uint8_t rate_control,
    uint32_t gop_seconds,
    uint32_t quality_level,
    int capture_sys_audio,
    int capture_mic,
    uint32_t *game_gain_permille,
    uint32_t *mic_gain_permille,
    void *ctx,
    YscVideoPacketFn on_video,
    YscAudioPacketFn on_audio,
    YscHeaderFn on_header,
    YscStatusFn on_status,
    char *adapter_out,
    size_t adapter_cap,
    char *encoder_out,
    size_t encoder_cap,
    int *is_hardware_out
) {
    (void)capture_mic;
    @autoreleasepool {
        id<MTLDevice> mtl = MTLCreateSystemDefaultDevice();
        if (mtl) {
            copy_cstr(adapter_out, adapter_cap, mtl.name);
        } else {
            copy_cstr(adapter_out, adapter_cap, @"Apple GPU");
        }

        if (@available(macOS 12.3, *)) {
            __block SCShareableContent *content = nil;
            __block NSError *contentErr = nil;
            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            [SCShareableContent getShareableContentExcludingDesktopWindows:NO
                                                      onScreenWindowsOnly:YES
                                                        completionHandler:^(SCShareableContent *c, NSError *e) {
                content = c;
                contentErr = e;
                dispatch_semaphore_signal(sem);
            }];
            if (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) != 0) {
                if (on_status) on_status(ctx, 1, "ScreenCaptureKit timed out (check Screen Recording permission)");
                return NULL;
            }
            if (contentErr || !content || content.displays.count == 0) {
                NSString *msg = contentErr
                    ? [NSString stringWithFormat:@"ScreenCaptureKit failed: %@ (grant Screen Recording permission in System Settings)", contentErr.localizedDescription]
                    : @"No capturable display found";
                if (on_status) on_status(ctx, 1, [msg UTF8String]);
                return NULL;
            }

            NSUInteger idx = monitor_index < content.displays.count ? monitor_index : 0;
            SCDisplay *display = content.displays[idx];
            uint32_t outW = (width > 0 ? width : (uint32_t)display.width) & ~1u;
            uint32_t outH = (height > 0 ? height : (uint32_t)display.height) & ~1u;
            // Account for Retina backing scale when native size is requested.
            if (width == 0 || height == 0) {
                CGDisplayModeRef mode = CGDisplayCopyDisplayMode(display.displayID);
                if (mode) {
                    if (width == 0) outW = (uint32_t)CGDisplayModeGetPixelWidth(mode) & ~1u;
                    if (height == 0) outH = (uint32_t)CGDisplayModeGetPixelHeight(mode) & ~1u;
                    CGDisplayModeRelease(mode);
                }
            }
            if (outW < 2) outW = 1280;
            if (outH < 2) outH = 720;

            YscCaptureSession *sess = [[YscCaptureSession alloc] init];
            sess.ctx = ctx;
            sess.onVideo = on_video;
            sess.onAudio = on_audio;
            sess.onHeader = on_header;
            sess.onStatus = on_status;
            sess.width = outW;
            sess.height = outH;
            sess.fps = fps > 0 ? fps : 60;
            sess.bitrateKbps = bitrate_kbps > 0 ? bitrate_kbps : 12000;
            sess.codec = codec;
            sess.rateControl = rate_control;
            sess.gopSeconds = gop_seconds > 0 ? gop_seconds : 1;
            sess.qualityLevel = quality_level;
            sess.gameGainPermille = game_gain_permille;
            sess.micGainPermille = mic_gain_permille;
            sess.videoQueue = dispatch_queue_create("dev.akmd.yascreenclipper.video", DISPATCH_QUEUE_SERIAL);
            sess.audioQueue = dispatch_queue_create("dev.akmd.yascreenclipper.audio", DISPATCH_QUEUE_SERIAL);

            NSString *encErr = nil;
            if (![sess setupEncoderWithHardwareOut:is_hardware_out encoderName:encoder_out encCap:encoder_cap error:&encErr]) {
                if (on_status) on_status(ctx, 1, [encErr UTF8String]);
                return NULL;
            }
            if (capture_sys_audio) {
                [sess setupAacEncoder];
            }

            SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
            SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
            cfg.width = outW;
            cfg.height = outH;
            cfg.minimumFrameInterval = CMTimeMake(1, (int32_t)sess.fps);
            // NV12 limited range (hardware native, zero sharpening filters).
            cfg.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
            cfg.queueDepth = 4;
            cfg.showsCursor = YES;
            if (@available(macOS 13.0, *)) {
                cfg.capturesAudio = capture_sys_audio ? YES : NO;
                cfg.sampleRate = 48000;
                cfg.channelCount = 2;
            }

            SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:sess];
            NSError *addErr = nil;
            if (![stream addStreamOutput:sess type:SCStreamOutputTypeScreen sampleHandlerQueue:sess.videoQueue error:&addErr]) {
                if (sess.vtSession) {
                    VTCompressionSessionInvalidate(sess.vtSession);
                    CFRelease(sess.vtSession);
                    sess.vtSession = NULL;
                }
                if (on_status) on_status(ctx, 1, [[addErr localizedDescription] UTF8String]);
                return NULL;
            }
            if (capture_sys_audio) {
                if (@available(macOS 13.0, *)) {
                    [stream addStreamOutput:sess type:SCStreamOutputTypeAudio sampleHandlerQueue:sess.audioQueue error:nil];
                }
            }

            __block NSError *startErr = nil;
            dispatch_semaphore_t startSem = dispatch_semaphore_create(0);
            [stream startCaptureWithCompletionHandler:^(NSError *e) {
                startErr = e;
                dispatch_semaphore_signal(startSem);
            }];
            if (dispatch_semaphore_wait(startSem, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) != 0 || startErr) {
                if (sess.vtSession) {
                    VTCompressionSessionInvalidate(sess.vtSession);
                    CFRelease(sess.vtSession);
                    sess.vtSession = NULL;
                }
                if (sess.aacConverter) {
                    AudioConverterDispose(sess.aacConverter);
                    sess.aacConverter = NULL;
                }
                NSString *msg = startErr ? startErr.localizedDescription : @"SCStream startCapture timed out";
                if (on_status) on_status(ctx, 1, [msg UTF8String]);
                return NULL;
            }

            sess.stream = stream;
            return (__bridge_retained void *)sess;
        } else {
            if (on_status) on_status(ctx, 1, "ScreenCaptureKit requires macOS 12.3 or later");
            return NULL;
        }
    }
}

void ysc_capture_force_keyframe(void *handle) {
    if (!handle) return;
    YscCaptureSession *sess = (__bridge YscCaptureSession *)handle;
    sess.forceKeyframe = 1;
}

void ysc_capture_stop(void *handle) {
    if (!handle) return;
    @autoreleasepool {
        YscCaptureSession *sess = (__bridge_transfer YscCaptureSession *)handle;
        if (sess.stream) {
            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            [sess.stream stopCaptureWithCompletionHandler:^(NSError *e) {
                (void)e;
                dispatch_semaphore_signal(sem);
            }];
            dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC));
            sess.stream = nil;
        }
        if (sess.vtSession) {
            VTCompressionSessionCompleteFrames(sess.vtSession, kCMTimeInvalid);
            VTCompressionSessionInvalidate(sess.vtSession);
            CFRelease(sess.vtSession);
            sess.vtSession = NULL;
        }
        if (sess.aacConverter) {
            AudioConverterDispose(sess.aacConverter);
            sess.aacConverter = NULL;
        }
    }
}

// ---------------------------------------------------------------------------
// AVAssetWriter MP4 pass-through muxer
// ---------------------------------------------------------------------------

typedef struct {
    const uint8_t *data;
    size_t len;
    int64_t pts_hns;
    int64_t dur_hns;
    int keyframe;
} YscPacket;

static CMVideoFormatDescriptionRef create_video_format_from_annexb(const uint8_t *seq, size_t len, uint8_t codec) {
    NSArray<NSData *> *nals = split_annexb_nals(seq, len);
    if (nals.count == 0) return NULL;
    NSMutableArray<NSData *> *params = [NSMutableArray array];
    for (NSData *nal in nals) {
        if (nal.length == 0) continue;
        const uint8_t *b = nal.bytes;
        if (codec == 0) {
            uint8_t t = b[0] & 0x1F;
            if (t == 7 || t == 8) [params addObject:nal];
        } else {
            uint8_t t = (b[0] >> 1) & 0x3F;
            if (t == 32 || t == 33 || t == 34) [params addObject:nal];
        }
    }
    if (params.count < 2) return NULL;
    const uint8_t **ptrs = (const uint8_t **)calloc(params.count, sizeof(uint8_t *));
    size_t *sizes = (size_t *)calloc(params.count, sizeof(size_t));
    for (NSUInteger i = 0; i < params.count; i++) {
        ptrs[i] = params[i].bytes;
        sizes[i] = params[i].length;
    }
    CMVideoFormatDescriptionRef fmt = NULL;
    if (codec == 0) {
        CMVideoFormatDescriptionCreateFromH264ParameterSets(
            kCFAllocatorDefault, params.count, ptrs, sizes, 4, &fmt
        );
    } else if (@available(macOS 10.13, *)) {
        CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            kCFAllocatorDefault, params.count, ptrs, sizes, 4, NULL, &fmt
        );
    }
    free(ptrs);
    free(sizes);
    return fmt;
}

static NSData *annexb_to_avcc(const uint8_t *data, size_t len, uint8_t codec) {
    NSArray<NSData *> *nals = split_annexb_nals(data, len);
    NSMutableData *out = [NSMutableData dataWithCapacity:len];
    for (NSData *nal in nals) {
        if (nal.length == 0) continue;
        const uint8_t *b = nal.bytes;
        if (codec == 0) {
            uint8_t t = b[0] & 0x1F;
            if (t == 7 || t == 8 || t == 9) continue; // param sets live in format desc
        } else {
            uint8_t t = (b[0] >> 1) & 0x3F;
            if (t == 32 || t == 33 || t == 34 || t == 35) continue;
        }
        uint32_t be_len = CFSwapInt32HostToBig((uint32_t)nal.length);
        [out appendBytes:&be_len length:4];
        [out appendData:nal];
    }
    return out;
}

static CMAudioFormatDescriptionRef create_aac_format_desc(void) {
    AudioStreamBasicDescription asbd = {0};
    asbd.mSampleRate = 48000.0;
    asbd.mFormatID = kAudioFormatMPEG4AAC;
    asbd.mChannelsPerFrame = 2;
    asbd.mFramesPerPacket = 1024;
    // Elementary stream descriptor magic cookie for AAC-LC 48kHz stereo.
    static const uint8_t cookie[] = {
        0x03, 0x19, 0x00, 0x02, 0x00,
        0x04, 0x11, 0x40, 0x15, 0x00, 0x00, 0x00, 0x00, 0x02, 0xEE, 0x00, 0x00, 0x02, 0xEE, 0x00,
        0x05, 0x02, 0x11, 0x90,
        0x06, 0x01, 0x02
    };
    CMAudioFormatDescriptionRef fmt = NULL;
    CMAudioFormatDescriptionCreate(
        kCFAllocatorDefault, &asbd, 0, NULL, sizeof(cookie), cookie, NULL, &fmt
    );
    return fmt;
}

int ysc_mux_mp4(
    const char *path_utf8,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    uint8_t codec,
    const uint8_t *seq_hdr,
    size_t seq_len,
    const YscPacket *video,
    size_t video_count,
    const YscPacket *audio,
    size_t audio_count,
    char *err_out,
    size_t err_cap
) {
    (void)width;
    (void)height;
    (void)fps;
    @autoreleasepool {
        if (!path_utf8 || !video || video_count == 0) {
            copy_err(err_out, err_cap, "no video packets to mux");
            return -1;
        }
        NSString *path = [NSString stringWithUTF8String:path_utf8];
        NSURL *url = [NSURL fileURLWithPath:path];
        [[NSFileManager defaultManager] removeItemAtURL:url error:nil];

        CMVideoFormatDescriptionRef vfmt = create_video_format_from_annexb(seq_hdr, seq_len, codec);
        if (!vfmt) {
            vfmt = create_video_format_from_annexb(video[0].data, video[0].len, codec);
        }
        if (!vfmt) {
            copy_err(err_out, err_cap, "could not parse H.264/HEVC parameter sets");
            return -1;
        }

        NSError *err = nil;
        AVAssetWriter *writer = [AVAssetWriter assetWriterWithURL:url fileType:AVFileTypeMPEG4 error:&err];
        if (!writer || err) {
            CFRelease(vfmt);
            copy_err(err_out, err_cap, err ? [err.localizedDescription UTF8String] : "AVAssetWriter init failed");
            return -1;
        }

        AVAssetWriterInput *vinput = [AVAssetWriterInput assetWriterInputWithMediaType:AVMediaTypeVideo
                                                                        outputSettings:nil
                                                                      sourceFormatHint:vfmt];
        vinput.expectsMediaDataInRealTime = NO;
        if (![writer canAddInput:vinput]) {
            CFRelease(vfmt);
            copy_err(err_out, err_cap, "AVAssetWriter rejected video input");
            return -1;
        }
        [writer addInput:vinput];

        CMAudioFormatDescriptionRef afmt = NULL;
        AVAssetWriterInput *ainput = nil;
        if (audio && audio_count > 0) {
            afmt = create_aac_format_desc();
            if (afmt) {
                ainput = [AVAssetWriterInput assetWriterInputWithMediaType:AVMediaTypeAudio
                                                            outputSettings:nil
                                                          sourceFormatHint:afmt];
                ainput.expectsMediaDataInRealTime = NO;
                if ([writer canAddInput:ainput]) {
                    [writer addInput:ainput];
                } else {
                    ainput = nil;
                }
            }
        }

        if (![writer startWriting]) {
            CFRelease(vfmt);
            if (afmt) CFRelease(afmt);
            copy_err(err_out, err_cap, writer.error ? [writer.error.localizedDescription UTF8String] : "startWriting failed");
            return -1;
        }
        [writer startSessionAtSourceTime:kCMTimeZero];

        int64_t basePts = video[0].pts_hns;
        int64_t videoEnd = video[video_count - 1].pts_hns + video[video_count - 1].dur_hns;

        for (size_t i = 0; i < video_count; i++) {
            while (!vinput.isReadyForMoreMediaData) {
                if (writer.status == AVAssetWriterStatusFailed) break;
                [NSThread sleepForTimeInterval:0.001];
            }
            if (writer.status == AVAssetWriterStatusFailed) break;

            NSData *avcc = annexb_to_avcc(video[i].data, video[i].len, codec);
            if (avcc.length == 0) continue;

            CMBlockBufferRef bb = NULL;
            if (CMBlockBufferCreateWithMemoryBlock(
                    kCFAllocatorDefault, NULL, avcc.length, kCFAllocatorDefault, NULL, 0, avcc.length, 0, &bb
                ) != noErr || !bb) {
                continue;
            }
            CMBlockBufferReplaceDataBytes(avcc.bytes, bb, 0, avcc.length);

            CMSampleTimingInfo timing = {0};
            timing.duration = CMTimeMake(video[i].dur_hns > 0 ? video[i].dur_hns : HNS_PER_SECOND / 60, HNS_PER_SECOND);
            timing.presentationTimeStamp = CMTimeMake(video[i].pts_hns - basePts, HNS_PER_SECOND);
            timing.decodeTimeStamp = kCMTimeInvalid;

            size_t sampleSize = avcc.length;
            CMSampleBufferRef sb = NULL;
            if (CMSampleBufferCreateReady(kCFAllocatorDefault, bb, vfmt, 1, 1, &timing, 1, &sampleSize, &sb) == noErr && sb) {
                CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sb, true);
                if (attachments && CFArrayGetCount(attachments) > 0) {
                    CFMutableDictionaryRef dict = (CFMutableDictionaryRef)CFArrayGetValueAtIndex(attachments, 0);
                    CFDictionarySetValue(dict, kCMSampleAttachmentKey_NotSync, video[i].keyframe ? kCFBooleanFalse : kCFBooleanTrue);
                }
                [vinput appendSampleBuffer:sb];
                CFRelease(sb);
            }
            CFRelease(bb);
        }
        [vinput markAsFinished];

        if (ainput && afmt) {
            for (size_t i = 0; i < audio_count; i++) {
                int64_t end = audio[i].pts_hns + audio[i].dur_hns;
                if (end <= basePts || audio[i].pts_hns >= videoEnd) continue;
                while (!ainput.isReadyForMoreMediaData) {
                    if (writer.status == AVAssetWriterStatusFailed) break;
                    [NSThread sleepForTimeInterval:0.001];
                }
                if (writer.status == AVAssetWriterStatusFailed) break;

                CMBlockBufferRef bb = NULL;
                if (CMBlockBufferCreateWithMemoryBlock(
                        kCFAllocatorDefault, NULL, audio[i].len, kCFAllocatorDefault, NULL, 0, audio[i].len, 0, &bb
                    ) != noErr || !bb) {
                    continue;
                }
                CMBlockBufferReplaceDataBytes(audio[i].data, bb, 0, audio[i].len);

                int64_t rel = audio[i].pts_hns - basePts;
                if (rel < 0) rel = 0;
                CMSampleTimingInfo timing = {0};
                timing.duration = CMTimeMake(audio[i].dur_hns > 0 ? audio[i].dur_hns : (1024LL * HNS_PER_SECOND) / 48000LL, HNS_PER_SECOND);
                timing.presentationTimeStamp = CMTimeMake(rel, HNS_PER_SECOND);
                timing.decodeTimeStamp = kCMTimeInvalid;

                size_t sampleSize = audio[i].len;
                CMSampleBufferRef sb = NULL;
                if (CMSampleBufferCreateReady(kCFAllocatorDefault, bb, afmt, 1, 1, &timing, 1, &sampleSize, &sb) == noErr && sb) {
                    [ainput appendSampleBuffer:sb];
                    CFRelease(sb);
                }
                CFRelease(bb);
            }
            [ainput markAsFinished];
        }

        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        [writer finishWritingWithCompletionHandler:^{
            dispatch_semaphore_signal(sem);
        }];
        dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 30 * NSEC_PER_SEC));

        CFRelease(vfmt);
        if (afmt) CFRelease(afmt);

        if (writer.status != AVAssetWriterStatusCompleted) {
            copy_err(err_out, err_cap, writer.error ? [writer.error.localizedDescription UTF8String] : "finishWriting failed");
            return -1;
        }
        return 0;
    }
}

// ---------------------------------------------------------------------------
// AVFoundation probe, thumbnail frame extract, and stream-copy trim
// ---------------------------------------------------------------------------

int ysc_probe_mp4(
    const char *path_utf8,
    float *duration_out,
    uint32_t *w_out,
    uint32_t *h_out,
    uint32_t *fps_out,
    int *has_audio_out,
    char *err_out,
    size_t err_cap
) {
    @autoreleasepool {
        if (!path_utf8) {
            copy_err(err_out, err_cap, "null path");
            return -1;
        }
        NSURL *url = [NSURL fileURLWithPath:[NSString stringWithUTF8String:path_utf8]];
        AVURLAsset *asset = [AVURLAsset assetWithURL:url];
        NSArray<AVAssetTrack *> *vtracks = [asset tracksWithMediaType:AVMediaTypeVideo];
        if (vtracks.count == 0) {
            copy_err(err_out, err_cap, "no video track");
            return -1;
        }
        AVAssetTrack *vt = vtracks[0];
        CGSize size = CGSizeApplyAffineTransform(vt.naturalSize, vt.preferredTransform);
        if (duration_out) *duration_out = (float)CMTimeGetSeconds(asset.duration);
        if (w_out) *w_out = (uint32_t)fabs(size.width);
        if (h_out) *h_out = (uint32_t)fabs(size.height);
        if (fps_out) *fps_out = vt.nominalFrameRate > 0 ? (uint32_t)(vt.nominalFrameRate + 0.5f) : 0;
        if (has_audio_out) *has_audio_out = [asset tracksWithMediaType:AVMediaTypeAudio].count > 0 ? 1 : 0;
        return 0;
    }
}

int ysc_extract_frame_bgra(
    const char *path_utf8,
    float at_seconds,
    uint32_t max_width,
    uint8_t **buf_out,
    uint32_t *w_out,
    uint32_t *h_out,
    char *err_out,
    size_t err_cap
) {
    @autoreleasepool {
        if (!path_utf8 || !buf_out || !w_out || !h_out) {
            copy_err(err_out, err_cap, "invalid arguments");
            return -1;
        }
        NSURL *url = [NSURL fileURLWithPath:[NSString stringWithUTF8String:path_utf8]];
        AVURLAsset *asset = [AVURLAsset assetWithURL:url];
        AVAssetImageGenerator *gen = [AVAssetImageGenerator assetImageGeneratorWithAsset:asset];
        gen.appliesPreferredTrackTransform = YES;
        gen.requestedTimeToleranceBefore = CMTimeMakeWithSeconds(0.1, 600);
        gen.requestedTimeToleranceAfter = CMTimeMakeWithSeconds(0.1, 600);
        if (max_width > 0) {
            gen.maximumSize = CGSizeMake(max_width, max_width);
        }
        NSError *err = nil;
        CMTime t = CMTimeMakeWithSeconds(at_seconds > 0 ? at_seconds : 0.0, 600);
        CGImageRef img = [gen copyCGImageAtTime:t actualTime:NULL error:&err];
        if (!img) {
            copy_err(err_out, err_cap, err ? [err.localizedDescription UTF8String] : "frame extract failed");
            return -1;
        }
        uint32_t w = (uint32_t)CGImageGetWidth(img);
        uint32_t h = (uint32_t)CGImageGetHeight(img);
        size_t bytes = (size_t)w * (size_t)h * 4;
        uint8_t *buf = (uint8_t *)malloc(bytes);
        if (!buf) {
            CGImageRelease(img);
            copy_err(err_out, err_cap, "out of memory");
            return -1;
        }
        CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
        CGContextRef ctx = CGBitmapContextCreate(
            buf, w, h, 8, (size_t)w * 4, cs,
            kCGBitmapByteOrder32Little | kCGImageAlphaPremultipliedFirst
        );
        CGColorSpaceRelease(cs);
        if (!ctx) {
            free(buf);
            CGImageRelease(img);
            copy_err(err_out, err_cap, "bitmap context creation failed");
            return -1;
        }
        CGContextDrawImage(ctx, CGRectMake(0, 0, w, h), img);
        CGContextRelease(ctx);
        CGImageRelease(img);

        *buf_out = buf;
        *w_out = w;
        *h_out = h;
        return 0;
    }
}

void ysc_free_buffer(uint8_t *buf) {
    if (buf) free(buf);
}

int ysc_trim_mp4(
    const char *src_utf8,
    const char *dst_utf8,
    float start_s,
    float end_s,
    float *dur_out,
    float *snapped_out,
    char *err_out,
    size_t err_cap
) {
    @autoreleasepool {
        if (!src_utf8 || !dst_utf8 || end_s <= start_s) {
            copy_err(err_out, err_cap, "invalid trim range");
            return -1;
        }
        NSURL *srcUrl = [NSURL fileURLWithPath:[NSString stringWithUTF8String:src_utf8]];
        NSURL *dstUrl = [NSURL fileURLWithPath:[NSString stringWithUTF8String:dst_utf8]];
        [[NSFileManager defaultManager] removeItemAtURL:dstUrl error:nil];

        AVURLAsset *asset = [AVURLAsset assetWithURL:srcUrl];
        AVAssetExportSession *session = [AVAssetExportSession exportSessionWithAsset:asset presetName:AVAssetExportPresetPassthrough];
        if (!session) {
            copy_err(err_out, err_cap, "AVAssetExportPresetPassthrough unavailable");
            return -1;
        }
        session.outputURL = dstUrl;
        session.outputFileType = AVFileTypeMPEG4;
        CMTime start = CMTimeMakeWithSeconds(start_s, 600);
        CMTime duration = CMTimeMakeWithSeconds(end_s - start_s, 600);
        session.timeRange = CMTimeRangeMake(start, duration);

        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        [session exportAsynchronouslyWithCompletionHandler:^{
            dispatch_semaphore_signal(sem);
        }];
        dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 60 * NSEC_PER_SEC));

        if (session.status != AVAssetExportSessionStatusCompleted) {
            copy_err(err_out, err_cap, session.error ? [session.error.localizedDescription UTF8String] : "trim export failed");
            return -1;
        }
        if (dur_out) *dur_out = end_s - start_s;
        if (snapped_out) *snapped_out = start_s;
        return 0;
    }
}
