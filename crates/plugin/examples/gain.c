/* The smallest useful plugin: a volume knob for the microphone.
 *
 *   cc -shared -fPIC -O2 -I crates/plugin/include crates/plugin/examples/gain.c -o plugin.dylib
 *
 * On Windows, in the "x64 Native Tools Command Prompt":
 *
 *   cl /LD /O2 /utf-8 /I crates/plugin/include crates/plugin/examples/gain.c /Fe:plugin.dll
 */
#include <math.h>
#include <stdlib.h>

#include "sleep_plugin.h"

typedef struct {
  float gain;
} node;

static void *create(const sleep_plugin *self, const char *directory, char *error, uint32_t error_size) {
  (void)self, (void)directory, (void)error, (void)error_size;
  return calloc(1, sizeof(node));
}

static void configure(void *data, const float *values, uint32_t count) {
  if (count == 1) ((node *)data)->gain = powf(10.0f, values[0] / 20.0f);
}

static void event(void *data, const sleep_event *event) { (void)data, (void)event; }

static int32_t process(void *data, sleep_block *block, char *error, uint32_t error_size) {
  (void)error, (void)error_size;
  for (uint32_t c = 0; c < block->channels; c++)
    for (int i = 0; i < SLEEP_CHUNK; i++) block->samples[c][i] *= ((node *)data)->gain;
  return 0;
}

static void destroy(void *data) { free(data); }

static const sleep_param params[] = {{"gain", "Усиление", "дБ", SLEEP_RANGE, -20, 20, 1, 0}};

static const sleep_plugin plugins[] = {{
    .id = "example_gain",
    .name = "Усиление",
    .about = "Делает микрофон громче или тише",
    .place = SLEEP_ANYWHERE,
    .max_channels = SLEEP_MAX_CHANNELS,
    .param_count = 1,
    .params = params,
    .create = create,
    .configure = configure,
    .event = event,
    .process = process,
    .destroy = destroy,
}};

static const sleep_library library = {SLEEP_ABI_VERSION, 1, plugins};

const sleep_library *sleep_plugin_library(void) { return &library; }
