/* Sleep screen capture plugins, ABI version 1.
 *
 * A plugin is a folder with a library named plugin.dylib, plugin.so or
 * plugin.dll in it. The library exports sleep_plugin_screen(), and may export
 * sleep_plugin_library() of sleep_plugin.h as well. It is loaded into the
 * client's process, with all of the client's rights, and never unloaded.
 *
 * The plugin only delivers pictures; the client encodes and sends them. Which
 * formats it can take depends on the encoder (see sleep_codec.h), so it names
 * them when a capture starts. Text is UTF-8.
 */
#ifndef SLEEP_SCREEN_H
#define SLEEP_SCREEN_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define SLEEP_SCREEN_ABI_VERSION 1

enum {
  /* `data` points to `height` rows of `stride` bytes: 8-bit B, G, R, A. */
  SLEEP_FRAME_BGRA = 0,
  /* macOS: `data` is a CVPixelBufferRef; `stride` is unused. Whoever retains it
   * may read it even after the frame is released. Nothing is copied or
   * converted if it is NV12 (420v) with the BT.601 matrix, and already fits the
   * limits given to start(). */
  SLEEP_FRAME_PIXEL_BUFFER = 1
};

typedef struct sleep_frame {
  uint32_t kind;
  uint32_t width, height; /* in pixels */
  uint32_t stride;
  const void *data; /* must not change until it is released */
  /* The client calls release(owner) once, from any thread, when it is done
   * with `data`. It may keep a frame for as long as the screen is still. */
  void *owner;
  void (*release)(void *owner);
} sleep_frame;

typedef struct sleep_screen_request {
  /* The picture should fit into these, keep its proportions, and have even
   * sides. */
  uint32_t max_width, max_height;
  uint32_t fps;
  /* The kinds of frames the client takes, SLEEP_FRAME_..., best first. Use the
   * first one you can deliver, for the whole capture; if there is none, fail.
   * Frames of any other kind are dropped. */
  uint32_t format_count;
  const uint32_t *formats;
} sleep_screen_request;

typedef struct sleep_screen_events {
  void *context; /* pass it back */
  /* Hands a frame over, from any thread. Returns quickly. Do not repeat a
   * picture that has not changed. */
  void (*frame)(void *context, const sleep_frame *frame);
  /* Capture ended by itself, say because the window was closed. */
  void (*ended)(void *context, const char *reason);
} sleep_screen_events;

typedef struct sleep_screen {
  uint32_t abi_version; /* SLEEP_SCREEN_ABI_VERSION */
  /* Calls add() for everything that can be shown, screens first. `id` is what
   * start() gets. Returns 0, or anything else with a message in `error`. Runs
   * on any thread, may be slow and may ask the user for permission. */
  int32_t (*list)(void (*add)(void *context, const char *id, const char *title), void *context, char *error,
                  uint32_t error_size);
  /* Starts a capture, or returns NULL with a message in `error`. `request` and
   * `events` are valid during the call: copy them. Several captures may exist
   * at once. */
  void *(*start)(const char *id, const sleep_screen_request *request, const sleep_screen_events *events, char *error,
                 uint32_t error_size);
  /* Must not return while an event is being sent, nor send any afterwards. */
  void (*stop)(void *capture);
} sleep_screen;

/* What is returned must stay valid forever. */
#if defined(_WIN32)
__declspec(dllexport)
#else
__attribute__((visibility("default")))
#endif
const sleep_screen *sleep_plugin_screen(void);

#ifdef __cplusplus
}
#endif
#endif
