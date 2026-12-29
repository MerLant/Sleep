/* Sleep video codec plugins, ABI version 1.
 *
 * A plugin is a folder with a library named plugin.dylib, plugin.so or
 * plugin.dll in it. The library exports sleep_plugin_codec(), and may export
 * the functions of sleep_plugin.h and sleep_screen.h as well. It is loaded into
 * the client's process, with all of the client's rights, and never unloaded.
 *
 * The client has no codec of its own. A plugin may bring an encoder, a decoder
 * or both; of the plugins the user allows, the client takes the encoder and the
 * decoder that were switched on last. The other side of a call may use another
 * plugin, so the stream is always H.264, Annex B, up to the constrained high
 * profile: no B-frames, one reference picture, parameter sets in front of every
 * keyframe, one access unit at a time, and the BT.601 matrix. Text is UTF-8.
 */
#ifndef SLEEP_CODEC_H
#define SLEEP_CODEC_H

#include <stdint.h>

#include "sleep_screen.h" /* sleep_frame */

#ifdef __cplusplus
extern "C" {
#endif

#define SLEEP_CODEC_ABI_VERSION 1

typedef struct sleep_encoder_config {
  uint32_t width, height; /* of the stream; scale frames of another size */
  uint32_t fps;
  uint32_t bitrate; /* bits per second */
} sleep_encoder_config;

typedef struct sleep_packet {
  uint64_t time; /* as passed to encode() */
  uint32_t keyframe; /* 0 or 1 */
  uint32_t size;
  const uint8_t *data; /* valid during the call */
} sleep_packet;

/* Both may be called from any thread, until close_decoder() returns. */
typedef struct sleep_decoder_events {
  void *context; /* pass it back */
  /* Hands over a picture that was not drawn in a view: SLEEP_FRAME_BGRA. */
  void (*picture)(void *context, const sleep_frame *picture);
  /* The view shows pictures of this size: for the first one, and whenever the
   * size changes. */
  void (*drawn)(void *context, uint32_t width, uint32_t height);
} sleep_decoder_events;

typedef struct sleep_codec {
  uint32_t abi_version; /* SLEEP_CODEC_ABI_VERSION */
  /* The kinds of frames encode() takes, SLEEP_FRAME_..., best first. They are
   * passed on to the plugin that captures the screen. Unused without an
   * encoder. */
  uint32_t format_count;
  const uint32_t *formats;

  /* The encoder: all four functions, or open_encoder is NULL.
   *
   * Opens an encoder, or returns NULL with a message in `error`. `packet` may
   * be called from any thread, in the order of the frames, until
   * close_encoder() returns. */
  void *(*open_encoder)(const sleep_encoder_config *config, void (*packet)(void *context, const sleep_packet *packet),
                        void *context, char *error, uint32_t error_size);
  /* Takes the frame over, as sleep_screen_events.frame() does: it has to be
   * released even if this fails. `time` is on a 90 kHz clock. The first frame
   * is always a keyframe, others if `keyframe` is not 0. Returns 0, or anything
   * else with a message in `error`. */
  int32_t (*encode)(void *encoder, const sleep_frame *frame, uint64_t time, uint32_t keyframe, char *error,
                    uint32_t error_size);
  void (*set_bitrate)(void *encoder, uint32_t bitrate);
  void (*close_encoder)(void *encoder);

  /* The decoder: all three functions, or open_decoder is NULL.
   *
   * Opens a decoder, or returns NULL with a message in `error`. With a `view`
   * from open_view() it draws the pictures there, and reports their size.
   * Without one, `view` is NULL, it hands them over as SLEEP_FRAME_BGRA. Every
   * decoder has to be able to do that: not all systems can show a view.
   * `events` is valid during the call: copy it. */
  void *(*open_decoder)(void *view, const sleep_decoder_events *events, char *error, uint32_t error_size);
  /* Decodes one access unit; `data` is valid during the call. `time` is that
   * of the picture, on a 90 kHz clock, and may start anew. Returns 0, or
   * anything else with a message in `error`; the client then goes on with a
   * keyframe. */
  int32_t (*decode)(void *decoder, const uint8_t *data, uint32_t size, uint64_t time, char *error,
                    uint32_t error_size);
  void (*close_decoder)(void *decoder);

  /* Optional: both functions, or open_view is NULL. For a plugin that shows
   * pictures itself, without a detour through memory.
   *
   * Opens a view, or returns NULL with a message in `error`. Called on the main
   * thread. `platform_view` receives what the system's windows are made of: an
   * NSView on macOS, in no other view yet. The client puts it into its window,
   * and from then on decides about its place and size; the plugin fits the
   * picture into it, keeps its proportions, and leaves the rest black. If the
   * window cannot take it, the client closes the view and does without. */
  void *(*open_view)(void **platform_view, char *error, uint32_t error_size);
  /* Called once no decoder uses the view any more, from any thread. The window
   * may still hold on to the platform's view for a moment. */
  void (*close_view)(void *view);
} sleep_codec;

/* What is returned must stay valid forever. The functions of one encoder or
 * decoder are never called at the same time, but maybe on different threads. */
#if defined(_WIN32)
__declspec(dllexport)
#else
__attribute__((visibility("default")))
#endif
const sleep_codec *sleep_plugin_codec(void);

#ifdef __cplusplus
}
#endif
#endif
