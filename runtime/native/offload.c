#include <node_api.h>
#include <stdlib.h>
#include <string.h>

// Commands typed in the Linux guest that run here instead (native/search/src/offload, guest/offload).
extern unsigned char *dsh_offload(const char *request, const unsigned char *cancel, size_t *size);
extern void dsh_offload_free(unsigned char *answer, size_t size);

typedef struct {
    napi_async_work work;
    napi_deferred deferred;
    napi_ref cancelRef;
    const unsigned char *cancel;
    char *request;
    unsigned char *answer;
    size_t size;
} Offload;

static void run_offload(napi_env env, void *data) {
    Offload *offload = data;
    offload->answer = dsh_offload(offload->request, offload->cancel, &offload->size);
}

static void finish_offload(napi_env env, napi_status status, void *data) {
    Offload *offload = data;
    napi_value value;
    void *bytes = NULL;
    if (status == napi_ok && offload->answer &&
        napi_create_buffer_copy(env, offload->size, offload->answer, &bytes, &value) == napi_ok) {
        napi_resolve_deferred(env, offload->deferred, value);
    } else {
        napi_value message, error;
        napi_create_string_utf8(env, "native offload failed", NAPI_AUTO_LENGTH, &message);
        napi_create_error(env, NULL, message, &error);
        napi_reject_deferred(env, offload->deferred, error);
    }
    dsh_offload_free(offload->answer, offload->size);
    napi_delete_reference(env, offload->cancelRef);
    napi_delete_async_work(env, offload->work);
    free(offload->request);
    free(offload);
}

/// offload(request: JSON string, cancel: Uint8Array of one byte) -> Promise<Buffer>: the encoded
/// answer (D + reason, or X + status + stdout length + stdout + stderr). Runs off the JavaScript
/// thread; the caller sets cancel[0] to give up.
napi_value offload_command(napi_env env, napi_callback_info info) {
    napi_value args[2], promise, name;
    size_t count = 2, length = 0, cancelLength = 0;
    void *cancel = NULL;
    napi_typedarray_type type;
    if (napi_get_cb_info(env, info, &count, args, NULL, NULL) != napi_ok || count != 2 ||
        napi_get_value_string_utf8(env, args[0], NULL, 0, &length) != napi_ok ||
        napi_get_typedarray_info(env, args[1], &type, &cancelLength, &cancel, NULL, NULL) != napi_ok ||
        type != napi_uint8_array || cancelLength < 1) {
        napi_throw_type_error(env, NULL, "expected a request string and a Uint8Array");
        return NULL;
    }
    Offload *offload = calloc(1, sizeof(Offload));
    if (!offload) { napi_throw_error(env, "ENOMEM", "out of memory"); return NULL; }
    offload->request = malloc(length + 1);
    if (!offload->request) { free(offload); napi_throw_error(env, "ENOMEM", "out of memory"); return NULL; }
    napi_get_value_string_utf8(env, args[0], offload->request, length + 1, NULL);
    offload->cancel = cancel;
    napi_create_reference(env, args[1], 1, &offload->cancelRef);
    napi_create_promise(env, &offload->deferred, &promise);
    napi_create_string_utf8(env, "dshOffload", NAPI_AUTO_LENGTH, &name);
    napi_create_async_work(env, NULL, name, run_offload, finish_offload, offload, &offload->work);
    napi_queue_async_work(env, offload->work);
    return promise;
}
