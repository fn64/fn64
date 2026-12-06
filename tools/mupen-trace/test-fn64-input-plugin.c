#define _POSIX_C_SOURCE 200809L
#define M64P_PLUGIN_PROTOTYPES
#include "m64p_common.h"
#include "m64p_plugin.h"
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

/* Compare the public button names in schedule order; the host union's byte
 * layout is not the controller protocol's u16 layout. */
static unsigned button_mask(BUTTONS pad) {
    return (pad.A_BUTTON << 15) | (pad.B_BUTTON << 14) |
           (pad.Z_TRIG << 13) | (pad.START_BUTTON << 12) |
           (pad.U_DPAD << 11) | (pad.D_DPAD << 10) |
           (pad.L_DPAD << 9) | (pad.R_DPAD << 8) |
           (pad.L_TRIG << 5) | (pad.R_TRIG << 4) |
           (pad.U_CBUTTON << 3) | (pad.D_CBUTTON << 2) |
           (pad.L_CBUTTON << 1) | pad.R_CBUTTON;
}

int main(void) {
    char path[] = "/tmp/fn64-mupen-input-XXXXXX";
    int fd = mkstemp(path);
    assert(fd >= 0);
    FILE *schedule = fdopen(fd, "w");
    assert(schedule);
    fputs("fn64.controller-input-schedule.v1\n", schedule);
    for (unsigned bit = 0; bit < 16; ++bit)
        fprintf(schedule, "1 %u %u %04x -128 127\n", bit, bit + 1, 1u << bit);
    fputs("3 1 2 9000 63 -64\n", schedule);
    assert(fclose(schedule) == 0);
    assert(setenv("FN64_INPUT_SCHEDULE", path, 1) == 0);
    assert(PluginStartup(NULL, NULL, NULL) == M64ERR_SUCCESS);
    assert(unlink(path) == 0);

    CONTROL ports[4] = {0};
    CONTROL_INFO info = { .Controls = ports };
    InitiateControllers(info);
    for (int p = 0; p < 4; ++p) {
        assert(ports[p].Present == (p == 1 || p == 3));
        assert(ports[p].RawData == 0 && ports[p].Plugin == PLUGIN_NONE);
        assert(ports[p].Type == CONT_TYPE_STANDARD);
    }
    BUTTONS pad = { .Value = ~0u };
    GetKeys(0, &pad);
    assert(pad.Value == 0);
    for (unsigned bit = 0; bit < 16; ++bit) {
        GetKeys(1, &pad);
        assert(button_mask(pad) == ((1u << bit) & 0xff3f));
        assert(pad.X_AXIS == -128 && pad.Y_AXIS == 127);
    }
    GetKeys(1, &pad);
    assert(pad.Value == 0);
    GetKeys(3, &pad);
    assert(pad.Value == 0);
    GetKeys(3, &pad);
    assert(button_mask(pad) == 0x9000 && pad.X_AXIS == 63 && pad.Y_AXIS == -64);
    assert(PluginShutdown() == M64ERR_SUCCESS);
    assert(unsetenv("FN64_INPUT_SCHEDULE") == 0);
    assert(PluginStartup(NULL, NULL, NULL) == M64ERR_SUCCESS);
    InitiateControllers(info);
    for (int p = 0; p < 4; ++p) assert(!ports[p].Present);
    assert(PluginShutdown() == M64ERR_SUCCESS);
    return 0;
}
