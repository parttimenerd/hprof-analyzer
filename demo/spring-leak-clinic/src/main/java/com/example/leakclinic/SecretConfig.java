package com.example.leakclinic;

import org.springframework.beans.factory.annotation.Value;
import org.springframework.stereotype.Component;

/**
 * Leak 7 — Secrets on the heap.
 *
 * Assembles the OpenAI API key from two halves at startup. The full key string
 * is then held as a field, ensuring it appears in any heap dump taken while the
 * app is running — exactly what hprof-analyzer's secret detection looks for.
 *
 * The split-at-source trick is realistic: real apps often build credentials from
 * environment fragments, config merges, or vault responses, yet the assembled
 * value still ends up as a plain java.lang.String on the heap.
 */
@Component
public class SecretConfig {

    /** Assembled OpenAI key — lives on the heap and is found by detect-secrets. */
    public final String openAiApiKey;

    public SecretConfig(
            @Value("${app.openai.api-key-part-a}") String partA,
            @Value("${app.openai.api-key-part-b}") String partB) {
        // The separator is the base64 encoding of "OpenAI".
        this.openAiApiKey = partA + "T3BlbkFJ" + partB;
    }
}
