/* Decode with the station's GStreamer when maind has no --gst-launch command.
 * This runs in its own firmware-ABI process. Only GStreamer's public message
 * layout is needed at build time; its shared library stays optional at runtime. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <gst/gst.h>
#include <stdio.h>

struct completion {
    GMainLoop *loop;
    void (*quit)(GMainLoop *);
    int success;
};

static gboolean message_received(GstBus *bus, GstMessage *message, gpointer data) {
    (void)bus;
    struct completion *state = data;
    switch (GST_MESSAGE_TYPE(message)) {
    case GST_MESSAGE_EOS:
    case GST_MESSAGE_ERROR:
        state->success = GST_MESSAGE_TYPE(message) == GST_MESSAGE_EOS;
        state->quit(state->loop);
        return FALSE;
    default:
        return TRUE;
    }
}

/* Firmware exports a subset of GStreamer. An incomplete API is a normal
 * unsupported decoder, including on machines that can still render PCM. */
#define LOAD(function) \
    __typeof__(&function) call_##function = dlsym(library, #function); \
    if (!call_##function) return 1

int decode_firmware(void) {
    void *library = dlopen("/system/vendor/quasar/libs/libquasar_gstreamer.so", RTLD_NOW | RTLD_LOCAL);
    if (!library) return 1;
    LOAD(gst_init_check);
    LOAD(gst_parse_launch);
    LOAD(gst_element_set_state);
    LOAD(gst_pipeline_get_bus);
    LOAD(gst_bus_add_watch);
    LOAD(gst_object_unref);
    LOAD(g_main_loop_new);
    LOAD(g_main_loop_run);
    LOAD(g_main_loop_quit);
    LOAD(g_main_loop_unref);
    if (!call_gst_init_check(NULL, NULL, NULL)) return 1;

    const char *plugins[] = {"coreelements", "typefindfunctions", "audioparsers",
                             "audioconvert", "audioresample", "libav", "playback"};
    for (size_t i = 0; i < sizeof(plugins) / sizeof(plugins[0]); ++i) {
        char symbol[64];
        snprintf(symbol, sizeof(symbol), "gst_plugin_%s_register", plugins[i]);
        void (*register_plugin)(void) = dlsym(library, symbol);
        if (!register_plugin) return 1;
        register_plugin();
    }
    // Some firmware builds also export qtdemux. Keep elementary streams
    // working when that optional plugin is absent.
    void (*register_mp4)(void) = dlsym(library, "gst_plugin_isomp4_register");
    if (register_mp4) register_mp4();
    GError *error = NULL;
    GstElement *pipeline = call_gst_parse_launch(
        "filesrc location=/proc/self/fd/3 ! decodebin ! audioconvert ! audioresample ! "
        "audio/x-raw,format=S16LE,layout=interleaved,channels=2,rate=48000 ! fdsink fd=4 sync=false", &error);
    if (!pipeline || error) return 1;
    GstBus *bus = call_gst_pipeline_get_bus(GST_PIPELINE_CAST(pipeline));
    struct completion state = {.loop = call_g_main_loop_new(NULL, FALSE), .quit = call_g_main_loop_quit};
    if (call_gst_bus_add_watch(bus, message_received, &state) &&
        call_gst_element_set_state(pipeline, GST_STATE_PLAYING) != GST_STATE_CHANGE_FAILURE) {
        call_g_main_loop_run(state.loop);
    }
    call_gst_element_set_state(pipeline, GST_STATE_NULL);
    call_gst_object_unref(bus);
    call_gst_object_unref(pipeline);
    call_g_main_loop_unref(state.loop);
    return state.success ? 0 : 1;
}
