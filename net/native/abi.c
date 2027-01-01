// Pointer-to-pointer and platform struct adapters. The caller owns every input and output.
#include <openssl/ssl.h>
#include <openssl/x509.h>
#include <string.h>
#include <stdlib.h>
#include <limits.h>
#include <sys/socket.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <zlib.h>
#include <brotli/decode.h>
#include <zstd.h>

static const struct { const char *der; long n; } roots[] = {
#include "../vendor/roots.inc"
};

int px_roots(SSL_CTX *ctx) {
    X509_STORE *s = SSL_CTX_get_cert_store(ctx);
    if (!s) return 0;
    for (size_t i=0; i<sizeof(roots)/sizeof(*roots); ++i) {
        const unsigned char *p=(const unsigned char *)roots[i].der;
        X509 *x=d2i_X509(NULL,&p,roots[i].n);
        if (!x) return 0;
        int ok=X509_STORE_add_cert(s,x);
        X509_free(x);
        if (!ok) return 0;
    }
    return 1;
}

int px_alpn(SSL *ssl) {
    const unsigned char *p=NULL;
    unsigned n=0;
    SSL_get0_alpn_selected(ssl,&p,&n);
    if (n==2 && !memcmp(p,"h2",2)) return 2;
    return !n || (n==8 && !memcmp(p,"http/1.1",8));
}

int px_keepalive(int fd, int seconds) {
    int on=1;
    if (setsockopt(fd,SOL_SOCKET,SO_KEEPALIVE,&on,sizeof on)) return 0;
#ifdef __APPLE__
    int opt=TCP_KEEPALIVE;
#else
    int opt=TCP_KEEPIDLE;
#endif
    return setsockopt(fd,IPPROTO_TCP,opt,&seconds,sizeof seconds)==0;
}

void *px_z_new(int bits) {
    z_stream *z=calloc(1,sizeof(*z));
    if (z && inflateInit2(z,bits)!=Z_OK) { free(z); return NULL; }
    return z;
}
void px_z_free(z_stream *z) { inflateEnd(z); free(z); }
int px_z_push(z_stream *z,const unsigned char *p,size_t n,unsigned char *q,size_t cap,size_t *used,size_t *made) {
    if (n>UINT_MAX || cap>UINT_MAX) return -1;
    z->next_in=(Bytef *)p; z->avail_in=(unsigned)n;
    z->next_out=q; z->avail_out=(unsigned)cap;
    int rc=inflate(z,Z_NO_FLUSH);
    *used=n-z->avail_in; *made=cap-z->avail_out;
    z->next_in=NULL; z->next_out=NULL;
    return rc==Z_STREAM_END ? 1 : rc==Z_OK || rc==Z_BUF_ERROR ? 0 : -1;
}
int px_br_push(BrotliDecoderState *b,const uint8_t *p,size_t n,uint8_t *q,size_t cap,size_t *used,size_t *made) {
    size_t in=n,out=cap;
    BrotliDecoderResult rc=BrotliDecoderDecompressStream(b,&in,&p,&out,&q,NULL);
    *used=n-in; *made=cap-out;
    return rc==BROTLI_DECODER_RESULT_SUCCESS ? 1 : rc==BROTLI_DECODER_RESULT_ERROR ? -1 : 0;
}
int px_zstd_push(ZSTD_DCtx *d,const void *p,size_t n,void *q,size_t cap,size_t *used,size_t *made) {
    ZSTD_inBuffer in={p,n,0};
    ZSTD_outBuffer out={q,cap,0};
    size_t rc=ZSTD_decompressStream(d,&out,&in);
    *used=in.pos; *made=out.pos;
    return ZSTD_isError(rc) ? -1 : rc==0;
}
