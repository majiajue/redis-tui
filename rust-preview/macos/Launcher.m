#import <AppKit/AppKit.h>

int main(void) {
    @autoreleasepool {
        NSURL *command = [NSBundle.mainBundle URLForResource:@"Start" withExtension:@"command"];
        NSString *message = @"无法打开“终端”。请确认 macOS 的“终端”应用可用。";

        if (command != nil) {
            NSTask *task = [[NSTask alloc] init];
            task.executableURL = [NSURL fileURLWithPath:@"/usr/bin/open"];
            task.arguments = @[@"-b", @"com.apple.Terminal", command.path];
            if ([task launchAndReturnError:NULL]) {
                [task waitUntilExit];
                if (task.terminationStatus == 0) {
                    return 0;
                }
            }
        } else {
            message = @"启动文件缺失。请重新解压完整的 Redis TUI 应用包。";
        }

        [NSApplication sharedApplication];
        if (@available(macOS 14.0, *)) {
            [NSApp activate];
        }
        NSAlert *alert = [[NSAlert alloc] init];
        alert.messageText = @"Redis TUI 无法启动";
        alert.informativeText = message;
        [alert addButtonWithTitle:@"好"];
        [alert runModal];
        return 1;
    }
}
