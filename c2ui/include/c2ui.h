/* Condemned 2 port: Ruffle (Flash / AS2 player) behind a C ABI.
 * Stands in for the Scaleform GFx movie interface the exe uses (ILTUI, docs/ui_spec.md):
 * movie -> game = ExternalInterface.call("<Group>.<Method>", ...) -> the external callback;
 * game -> movie = c2ui_invoke ("Game_<Group>_<Fn>") and c2ui_set_variable ("_global.g_*Monolith*").
 * Not thread-safe: call everything for one handle from one thread. */
#ifndef C2UI_H
#define C2UI_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct c2ui c2ui;
typedef struct c2ui_ctx c2ui_ctx; /* live movie during an external callback */

enum {
    C2UI_UNDEFINED = 0,
    C2UI_NULL = 1,
    C2UI_BOOL = 2,
    C2UI_NUMBER = 3,
    C2UI_STRING = 4,
    C2UI_LIST = 5,   /* items[0..count) */
    C2UI_OBJECT = 6, /* keys[i] -> items[i], count pairs */
};

typedef struct c2ui_value {
    int32_t type;
    int32_t b;                       /* BOOL */
    double n;                        /* NUMBER */
    const char *s;                   /* STRING, UTF-8 */
    const struct c2ui_value *items;  /* LIST / OBJECT */
    const char *const *keys;         /* OBJECT */
    uint32_t count;                  /* LIST / OBJECT */
} c2ui_value;

/* Values c2ui hands out (callback args, results) stay valid until the next c2ui call on the
 * same handle (callback args: until the callback returns).  Values passed in are copied. */

/* Movie -> host: ExternalInterface.call(name, args...).  `result` starts UNDEFINED; strings it
 * points to must stay valid until the callback returns.  `ctx` lets the callback read / write
 * movie variables re-entrantly (the movie is busy, so c2ui_set_variable would not work there). */
typedef void (*c2ui_external_fn)(void *user, c2ui_ctx *ctx, const char *name,
                                 const c2ui_value *args, uint32_t argc, c2ui_value *result);
/* level 0 = trace(), 1 = AVM warning */
typedef void (*c2ui_log_fn)(void *user, int level, const char *msg);

enum { C2UI_CREATE_NO_GPU = 1 }; /* null renderer: no c2ui_render, for headless tests */

/* Loads a .swf (imports resolve next to it).  width / height 0 = the movie's own size.
 * Returns NULL on failure (c2ui_last_error()). */
c2ui *c2ui_create(const char *swf_path, uint32_t width, uint32_t height, uint32_t flags);
void c2ui_destroy(c2ui *ui);
const char *c2ui_last_error(void);

void c2ui_set_external_callback(c2ui *ui, c2ui_external_fn fn, void *user);
void c2ui_set_log_callback(c2ui *ui, c2ui_log_fn fn, void *user);

/* GFx SetTranslator: one translator for every movie on this thread.  It gets a text field's whole
 * text when it starts with '#' (the SWF's initial text and text set from ActionScript) and returns
 * the replacement (UTF-8, valid until the next call), or NULL / "" to keep the text.  NULL fn removes it. */
typedef const char *(*c2ui_translate_fn)(void *user, const char *text);
void c2ui_set_translator(c2ui_translate_fn fn, void *user);

/* Movie stage size in pixels, and the render target size. */
void c2ui_movie_size(const c2ui *ui, uint32_t *w, uint32_t *h);
void c2ui_target_size(const c2ui *ui, uint32_t *w, uint32_t *h);
/* A new render target size (GFx SetViewport; 0 x 0 = the movie size). */
void c2ui_set_viewport(c2ui *ui, uint32_t w, uint32_t h);
double c2ui_frame_rate(const c2ui *ui);

/* Runs as many movie frames as `dt` seconds cover (the movie's own frame rate), plus timers
 * and pending loads. */
void c2ui_advance(c2ui *ui, double dt_seconds);
/* Runs exactly one movie frame. */
void c2ui_run_frame(c2ui *ui);

/* AS2 call by path: "a.b.Fn" calls Fn on a.b; a bare name resolves from the root.
 * Returns 1 on success (out may be NULL). */
int c2ui_invoke(c2ui *ui, const char *path, const c2ui_value *args, uint32_t argc, c2ui_value *out);
int c2ui_set_variable(c2ui *ui, const char *path, const c2ui_value *value);
int c2ui_get_variable(c2ui *ui, const char *path, c2ui_value *out);
int c2ui_ctx_set_variable(c2ui_ctx *ctx, const char *path, const c2ui_value *value);
int c2ui_ctx_get_variable(c2ui_ctx *ctx, const char *path, c2ui_value *out);

/* Input (stage pixels for the mouse).  Keys: a printable character, or one of C2UI_KEY_*. */
enum {
    C2UI_KEY_ENTER = 0x10001, C2UI_KEY_ESCAPE, C2UI_KEY_TAB, C2UI_KEY_BACKSPACE,
    C2UI_KEY_UP, C2UI_KEY_DOWN, C2UI_KEY_LEFT, C2UI_KEY_RIGHT, C2UI_KEY_SPACE, C2UI_KEY_SHIFT,
};
enum {
    C2UI_PAD_SOUTH = 0, C2UI_PAD_EAST, C2UI_PAD_NORTH, C2UI_PAD_WEST,
    C2UI_PAD_LB, C2UI_PAD_LT, C2UI_PAD_RB, C2UI_PAD_RT, C2UI_PAD_SELECT, C2UI_PAD_START,
    C2UI_PAD_UP, C2UI_PAD_DOWN, C2UI_PAD_LEFT, C2UI_PAD_RIGHT,
};
void c2ui_mouse_move(c2ui *ui, double x, double y);
void c2ui_mouse_button(c2ui *ui, double x, double y, int button /* 0 left 1 right 2 middle */, int down);
void c2ui_key(c2ui *ui, uint32_t key, int down);
void c2ui_pad_button(c2ui *ui, uint32_t button, int down);

/* Renders the current frame (transparent background) and reads it back as RGBA8 rows of
 * `stride` bytes (target size).  Returns 0 with C2UI_CREATE_NO_GPU or on failure. */
int c2ui_render(c2ui *ui, uint8_t *rgba, uint32_t stride);

#ifdef __cplusplus
}
#endif
#endif
