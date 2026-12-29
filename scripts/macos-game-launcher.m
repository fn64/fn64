#import <Foundation/Foundation.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int hasOption(int argc, char **argv, const char *name) {
    size_t length = strlen(name);
    for (int index = 1; index < argc; ++index) {
        if (strncmp(argv[index], name, length) == 0 &&
            (argv[index][length] == '\0' || argv[index][length] == '=')) {
            return 1;
        }
    }
    return 0;
}

int main(int argc, char **argv) {
    @autoreleasepool {
        NSBundle *bundle = NSBundle.mainBundle;
        NSString *romName = [bundle objectForInfoDictionaryKey:@"FN64ROMFile"];
        BOOL isRomless = [[bundle objectForInfoDictionaryKey:@"FN64Romless"] boolValue];
        NSString *renderer = [bundle objectForInfoDictionaryKey:@"FN64Renderer"];
        id rawRaster = [bundle objectForInfoDictionaryKey:@"FN64RawRaster"];
        NSString *game = [bundle pathForAuxiliaryExecutable:@"GameRuntime"];
        BOOL native = [[bundle objectForInfoDictionaryKey:@"FN64Native"] boolValue];
        NSString *config = [bundle pathForResource:@"fn64" ofType:@"toml"];
        NSString *context = [bundle pathForResource:@"boot-context" ofType:@"json"];
        NSString *rom = (!isRomless && romName.length)
            ? [bundle pathForResource:romName ofType:nil inDirectory:@"rom"]
            : nil;
        if (!game || (!native && !context) || !renderer.length || (!isRomless && !rom)) {
            fputs("fn64: missing game, ROM, boot context or renderer in the app bundle\n", stderr);
            return 1;
        }
        const char *parallelRaster = NULL;
        if (rawRaster != nil) {
            if ([rawRaster isKindOfClass:NSString.class] && [rawRaster isEqualToString:@"inline"]) {
                parallelRaster = "0";
            } else if ([rawRaster isKindOfClass:NSString.class] && [rawRaster isEqualToString:@"parallel"]) {
                parallelRaster = "1";
            } else {
                fputs("fn64: invalid FN64RawRaster in the app bundle\n", stderr);
                return 1;
            }
        }
        // overwrite=0 keeps an explicit runtime ROM / FN64_PARALLEL_RASTER override intact.
        if ((rom && setenv("ROM", rom.fileSystemRepresentation, 0)) ||
            setenv("FN64_ABSENT_N64DD", "1", 1) ||
            (parallelRaster && setenv("FN64_PARALLEL_RASTER", parallelRaster, 0))) {
            perror("fn64: prepare game environment");
            return 1;
        }
        const char *child[argc + 8];
        size_t index = 0;
        child[index++] = game.fileSystemRepresentation;
        if (native) child[index++] = "--standalone";
        if (argc == 1 && !native) child[index++] = "--settings";
        if (config && !hasOption(argc, argv, "--config")) {
            child[index++] = "--config";
            child[index++] = config.fileSystemRepresentation;
        }
        if (!config && !hasOption(argc, argv, "--render")) {
            child[index++] = "--render";
            child[index++] = getenv("FN64_RENDER") ?: renderer.UTF8String;
        }
        if (context && !hasOption(argc, argv, "--boot-context")) {
            child[index++] = "--boot-context";
            child[index++] = getenv("FN64_BOOT_CONTEXT") ?: context.fileSystemRepresentation;
        }
        for (int i = 1; i < argc; ++i) {
            child[index++] = argv[i];
        }
        child[index] = NULL;
        execv(child[0], (char *const *)child);
        perror("fn64: launch linked game");
        return 1;
    }
}
