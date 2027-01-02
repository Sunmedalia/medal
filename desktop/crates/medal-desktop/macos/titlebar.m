// macOS AppKit bridge for Medal Desktop's custom 40px transparent titlebar.
//
// GPUI 0.2.2 creates a full-size content view (`NSFullSizeContentViewWindowMask`)
// without implementing `-[NSView _opaqueRectForWindowMoveWhenInTitlebar]` or
// `Window::start_window_move()` on macOS. On macOS (especially macOS 26/27 where
// the native titlebar gesture strip spans 32pt), AppKit's `NSThemeFrame` gesture
// recognizers intercept double-clicks on custom titlebar buttons (such as the
// sidebar toggle button) and zoom/restore the window.
//
// Matching GPUI 0.3's `app_owns_titlebar_drag` design:
// 1. Implement `-[GPUIView _opaqueRectForWindowMoveWhenInTitlebar]` returning
//    `self.bounds` for full-size content view windows so AppKit never intercepts
//    clicks or double-clicks inside GPUI's content view (eliminating accidental
//    window zoom on buttons and macOS 27's titlebar click delay while keeping
//    native traffic lights and Window-menu tiling intact).
// 2. Preserve native Window Server dragging (`-[NSWindow performWindowDragWithEvent:]`)
//    when dragging empty non-interactive regions of the 40pt custom titlebar.

#import <AppKit/AppKit.h>
#import <objc/runtime.h>
#include <math.h>
#include <stdio.h>

static const CGFloat kMedalTitlebarHeight = 40.0;
static const CGFloat kMedalWindowDragThreshold = 2.0;

static void (*gOrigMouseDown)(id, SEL, NSEvent *) = NULL;
static void (*gOrigMouseDragged)(id, SEL, NSEvent *) = NULL;
static void (*gOrigMouseUp)(id, SEL, NSEvent *) = NULL;
static const void *kPendingDragEventKey = &kPendingDragEventKey;

static BOOL medal_isFullSizeContentWindow(NSWindow *window) {
    if (window == nil) {
        return NO;
    }
    NSWindowStyleMask mask = window.styleMask;
    return (mask & NSWindowStyleMaskTitled) != 0 &&
           (mask & NSWindowStyleMaskFullSizeContentView) != 0;
}

static BOOL medal_isPointInTitlebar(NSView *view, NSEvent *event) {
    NSPoint localPoint = [view convertPoint:event.locationInWindow fromView:nil];
    NSRect bounds = view.bounds;
    if (localPoint.x < 0.0 || localPoint.x > bounds.size.width) {
        return NO;
    }
    CGFloat yTop = view.isFlipped ? localPoint.y : (bounds.size.height - localPoint.y);
    return yTop >= 0.0 && yTop <= kMedalTitlebarHeight;
}

static BOOL medal_canStartWindowDrag(NSView *view, NSEvent *event) {
    if (event.clickCount != 1) {
        return NO;
    }
    if ((event.modifierFlags & NSEventModifierFlagControl) != 0) {
        return NO;
    }
    NSWindow *window = view.window;
    if (!medal_isFullSizeContentWindow(window) || !window.isMovable) {
        return NO;
    }
    if ((window.styleMask & NSWindowStyleMaskFullScreen) != 0) {
        return NO;
    }
    if (!medal_isPointInTitlebar(view, event)) {
        return NO;
    }
    // Interactive titlebar controls (buttons, resize handles, inputs) set a
    // non-arrow cursor (pointingHandCursor, IBeamCursor, resize cursors).
    // Empty titlebar drag spacers keep the default arrow cursor.
    NSCursor *current = [NSCursor currentCursor];
    NSCursor *arrow = [NSCursor arrowCursor];
    return current == arrow || [current isEqual:arrow];
}

static NSRect medal_opaqueRectForWindowMoveWhenInTitlebar(id self, SEL _cmd) {
    (void)_cmd;
    NSView *view = (NSView *)self;
    if (medal_isFullSizeContentWindow(view.window)) {
        return view.bounds;
    }
    return NSZeroRect;
}

static void medal_mouseDown(id self, SEL _cmd, NSEvent *event) {
    objc_setAssociatedObject(self, kPendingDragEventKey, nil, OBJC_ASSOCIATION_RETAIN_NONATOMIC);

    if (gOrigMouseDown != NULL) {
        gOrigMouseDown(self, _cmd, event);
    }

    NSView *view = (NSView *)self;
    if (medal_canStartWindowDrag(view, event)) {
        objc_setAssociatedObject(
            self,
            kPendingDragEventKey,
            event,
            OBJC_ASSOCIATION_RETAIN_NONATOMIC
        );
    }
}

static void medal_mouseDragged(id self, SEL _cmd, NSEvent *event) {
    NSEvent *downEvent = objc_getAssociatedObject(self, kPendingDragEventKey);
    if (downEvent != nil) {
        NSPoint start = downEvent.locationInWindow;
        NSPoint cur = event.locationInWindow;
        CGFloat dist = hypot(cur.x - start.x, cur.y - start.y);
        if (dist >= kMedalWindowDragThreshold) {
            objc_setAssociatedObject(
                self,
                kPendingDragEventKey,
                nil,
                OBJC_ASSOCIATION_RETAIN_NONATOMIC
            );
            NSWindow *window = [(NSView *)self window];
            if (window != nil) {
                [window performWindowDragWithEvent:downEvent];
            }
        }
        // Do not forward pending titlebar drags to GPUI's `mouseDragged:`,
        // because GPUI starts a synthetic drag timer expecting a `mouseUp:`
        // that AppKit's `performWindowDragWithEvent:` does not guarantee.
        return;
    }

    if (gOrigMouseDragged != NULL) {
        gOrigMouseDragged(self, _cmd, event);
    }
}

static void medal_mouseUp(id self, SEL _cmd, NSEvent *event) {
    objc_setAssociatedObject(self, kPendingDragEventKey, nil, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
    if (gOrigMouseUp != NULL) {
        gOrigMouseUp(self, _cmd, event);
    }
}

static BOOL medal_isDirectInstanceMethod(Class cls, SEL sel, Method method) {
    if (method == NULL) {
        return NO;
    }
    Class superCls = class_getSuperclass(cls);
    if (superCls == Nil) {
        return YES;
    }
    Method superMethod = class_getInstanceMethod(superCls, sel);
    return superMethod == NULL || method_getImplementation(method) != method_getImplementation(superMethod);
}

static BOOL medal_installTitlebarHook(void) {
    static BOOL gInstalled = NO;
    if (gInstalled) {
        return YES;
    }

    Class gpuiViewClass = objc_getClass("GPUIView");
    if (gpuiViewClass == Nil) {
        return NO;
    }

    SEL opaqueSel = sel_registerName("_opaqueRectForWindowMoveWhenInTitlebar");
    char opaqueTypes[64];
    int written = snprintf(opaqueTypes, sizeof(opaqueTypes), "%s@:", @encode(NSRect));
    if (written > 0 && (size_t)written < sizeof(opaqueTypes)) {
        (void)class_addMethod(
            gpuiViewClass,
            opaqueSel,
            (IMP)medal_opaqueRectForWindowMoveWhenInTitlebar,
            opaqueTypes
        );
    }

    Method downMethod = class_getInstanceMethod(gpuiViewClass, @selector(mouseDown:));
    if (medal_isDirectInstanceMethod(gpuiViewClass, @selector(mouseDown:), downMethod)) {
        gOrigMouseDown =
            (void (*)(id, SEL, NSEvent *))method_setImplementation(downMethod, (IMP)medal_mouseDown);
    }

    Method draggedMethod = class_getInstanceMethod(gpuiViewClass, @selector(mouseDragged:));
    if (medal_isDirectInstanceMethod(gpuiViewClass, @selector(mouseDragged:), draggedMethod)) {
        gOrigMouseDragged = (void (*)(id, SEL, NSEvent *))method_setImplementation(
            draggedMethod,
            (IMP)medal_mouseDragged
        );
    }

    Method upMethod = class_getInstanceMethod(gpuiViewClass, @selector(mouseUp:));
    if (medal_isDirectInstanceMethod(gpuiViewClass, @selector(mouseUp:), upMethod)) {
        gOrigMouseUp =
            (void (*)(id, SEL, NSEvent *))method_setImplementation(upMethod, (IMP)medal_mouseUp);
    }

    gInstalled = YES;
    return YES;
}

@interface MedalMacTitlebarBridge : NSObject
@end

@implementation MedalMacTitlebarBridge

+ (void)load {
    if (medal_installTitlebarHook()) {
        return;
    }

    NSNotificationCenter *center = [NSNotificationCenter defaultCenter];
    __block id willLaunchObserver = nil;
    __block id becomeKeyObserver = nil;

    void (^tryInstall)(NSNotification *) = ^(NSNotification *note) {
        (void)note;
        if (medal_installTitlebarHook()) {
            if (willLaunchObserver != nil) {
                [center removeObserver:willLaunchObserver];
                willLaunchObserver = nil;
            }
            if (becomeKeyObserver != nil) {
                [center removeObserver:becomeKeyObserver];
                becomeKeyObserver = nil;
            }
        }
    };

    willLaunchObserver = [center addObserverForName:NSApplicationWillFinishLaunchingNotification
                                             object:nil
                                              queue:nil
                                         usingBlock:tryInstall];
    becomeKeyObserver = [center addObserverForName:NSWindowDidBecomeKeyNotification
                                            object:nil
                                             queue:nil
                                        usingBlock:tryInstall];
}

@end
