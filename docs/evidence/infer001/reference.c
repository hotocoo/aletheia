// What llama.cpp answers for one prompt, straight from its library (ADR-273).
//
//   reference MODEL tok HEXPROMPT      ->  id,id,...
//   reference MODEL gen HEXPROMPT N    ->  HEXTEXT id,id,... margin,margin,...
//
// `gen` decodes greedily on the CPU: at each step the first of the highest logits is taken,
// up to N tokens or until the model's end-of-generation token. The ids are the whole
// sequence, prompt first. Each margin is the gap between the highest and the second highest
// logit at one generated position, in thousandths, rounded down: how close llama.cpp's own
// choice was. The ids come from the library's own token ids, never from re-reading its text,
// because a control token prints as nothing.
//
// Built and driven by make_reference.py.

#include <llama.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

// Most tokens one prompt in the corpus can become.
#define MAX_TOKENS 4096
// Longest text of one token.
#define MAX_PIECE 256
// Context the reference decodes in.
#define N_CTX 2048

static void quiet(enum ggml_log_level level, const char *text, void *user) {
    (void)level;
    (void)text;
    (void)user;
}

static int unhex(const char *hex, char *out) {
    int n = 0;
    for (; hex[0] && hex[1]; hex += 2) {
        unsigned byte;
        sscanf(hex, "%2x", &byte);
        out[n++] = (char)byte;
    }
    return n;
}

int main(int argc, char **argv) {
    if (argc < 4) {
        fprintf(stderr, "usage: reference MODEL tok|gen HEXPROMPT [N]\n");
        return 2;
    }
    llama_log_set(quiet, NULL);
    llama_backend_init();
    // No device: the reference is the CPU's answer.
    static ggml_backend_dev_t no_devices[] = {NULL};
    struct llama_model_params mp = llama_model_default_params();
    mp.devices = no_devices;
    mp.n_gpu_layers = 0;
    struct llama_model *model = llama_model_load_from_file(argv[1], mp);
    if (!model) return 1;
    const struct llama_vocab *vocab = llama_model_get_vocab(model);

    char *prompt = malloc(strlen(argv[3]) / 2 + 1);
    int prompt_len = unhex(argv[3], prompt);
    llama_token ids[MAX_TOKENS];
    // Special tokens are added (the BOS) but never parsed out of the prompt's text.
    int n = llama_tokenize(vocab, prompt, prompt_len, ids, MAX_TOKENS, true, false);
    if (n < 0) return 1;

    if (strcmp(argv[2], "tok") == 0) {
        for (int i = 0; i < n; i++) printf(i ? ",%d" : "%d", ids[i]);
        printf("\n");
        return 0;
    }

    int n_new = argc > 4 ? atoi(argv[4]) : 0;
    struct llama_context_params cp = llama_context_default_params();
    cp.n_ctx = N_CTX;
    cp.n_threads = 1;
    cp.n_threads_batch = 1;
    struct llama_context *ctx = llama_init_from_model(model, cp);
    if (!ctx) return 1;
    int n_vocab = llama_vocab_n_tokens(vocab);
    int *margins = malloc(sizeof(int) * (size_t)n_new);
    int n_margins = 0;
    int n_prompt = n;

    if (llama_decode(ctx, llama_batch_get_one(ids, n))) return 1;
    for (int step = 0; step < n_new && n < MAX_TOKENS; step++) {
        const float *logits = llama_get_logits_ith(ctx, -1);
        int best = 0;
        for (int i = 1; i < n_vocab; i++)
            if (logits[i] > logits[best]) best = i;
        float second = -1e30f;
        for (int i = 0; i < n_vocab; i++)
            if (i != best && logits[i] > second) second = logits[i];
        if (llama_vocab_is_eog(vocab, best)) break;
        margins[n_margins++] = (int)((logits[best] - second) * 1000.0f);
        ids[n] = best;
        if (llama_decode(ctx, llama_batch_get_one(&ids[n], 1))) return 1;
        n++;
    }

    for (int i = n_prompt; i < n; i++) {
        char piece[MAX_PIECE];
        int len = llama_token_to_piece(vocab, ids[i], piece, MAX_PIECE, 0, false);
        for (int j = 0; j < len; j++) printf("%02x", (unsigned char)piece[j]);
    }
    printf(" ");
    for (int i = 0; i < n; i++) printf(i ? ",%d" : "%d", ids[i]);
    printf(" ");
    for (int i = 0; i < n_margins; i++) printf(i ? ",%d" : "%d", margins[i]);
    printf("\n");
    return 0;
}
