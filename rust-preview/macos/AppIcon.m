#import <AppKit/AppKit.h>

static NSColor *color(unsigned int hex) {
    return [NSColor colorWithSRGBRed:((hex >> 16) & 255) / 255.0
                             green:((hex >> 8) & 255) / 255.0
                              blue:(hex & 255) / 255.0
                             alpha:1];
}

static void roundedRect(NSRect rect, CGFloat radius, NSColor *fill, NSColor *stroke, CGFloat lineWidth) {
    NSBezierPath *path = [NSBezierPath bezierPathWithRoundedRect:rect xRadius:radius yRadius:radius];
    [fill setFill];
    [path fill];
    if (stroke != nil) {
        [stroke setStroke];
        path.lineWidth = lineWidth;
        [path stroke];
    }
}

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        if (argc != 2) {
            return 2;
        }
        NSBitmapImageRep *image = [[NSBitmapImageRep alloc]
            initWithBitmapDataPlanes:NULL pixelsWide:1024 pixelsHigh:1024
            bitsPerSample:8 samplesPerPixel:4 hasAlpha:YES isPlanar:NO
            colorSpaceName:NSCalibratedRGBColorSpace bytesPerRow:0 bitsPerPixel:0];

        [NSGraphicsContext saveGraphicsState];
        NSGraphicsContext.currentContext = [NSGraphicsContext graphicsContextWithBitmapImageRep:image];
        roundedRect(NSMakeRect(88, 72, 848, 848), 192, [color(0x0c1420) colorWithAlphaComponent:0.22], nil, 0);
        NSBezierPath *shell = [NSBezierPath bezierPathWithRoundedRect:NSMakeRect(88, 88, 848, 848) xRadius:192 yRadius:192];
        NSGradient *gradient = [[NSGradient alloc] initWithStartingColor:color(0x101923) endingColor:color(0x284353)];
        [gradient drawInBezierPath:shell angle:90];
        [color(0x465f70) setStroke];
        shell.lineWidth = 4;
        [shell stroke];
        roundedRect(NSMakeRect(188, 244, 648, 532), 80, color(0x102a36), color(0x58788a), 10);
        [color(0x58788a) setFill];
        NSRectFill(NSMakeRect(193, 664, 638, 8));

        const unsigned int lights[] = {0xff8b74, 0xefc279, 0x71dbc5};
        for (int index = 0; index < 3; index++) {
            [color(lights[index]) setFill];
            [[NSBezierPath bezierPathWithOvalInRect:NSMakeRect(242 + index * 43, 709, 26, 26)] fill];
        }
        NSBezierPath *prompt = [NSBezierPath bezierPath];
        prompt.lineWidth = 45;
        prompt.lineCapStyle = NSLineCapStyleRound;
        prompt.lineJoinStyle = NSLineJoinStyleRound;
        [prompt moveToPoint:NSMakePoint(312, 571)];
        [prompt lineToPoint:NSMakePoint(432, 476)];
        [prompt lineToPoint:NSMakePoint(312, 381)];
        [prompt moveToPoint:NSMakePoint(496, 381)];
        [prompt lineToPoint:NSMakePoint(666, 381)];
        [color(0x80e9d9) setStroke];
        [prompt stroke];
        [NSGraphicsContext restoreGraphicsState];

        NSData *png = [image representationUsingType:NSBitmapImageFileTypePNG properties:@{}];
        return [png writeToFile:[NSString stringWithUTF8String:argv[1]] atomically:YES] ? 0 : 1;
    }
}
