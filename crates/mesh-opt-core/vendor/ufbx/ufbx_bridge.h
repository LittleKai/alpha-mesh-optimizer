#ifndef ALPHA_UFBX_BRIDGE_H
#define ALPHA_UFBX_BRIDGE_H

#include <stddef.h>
#include <stdint.h>
#include <stdbool.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct AlphaUfbxScene AlphaUfbxScene;

typedef size_t (*alpha_stream_read_fn)(void *user, void *data, size_t size);
typedef bool (*alpha_stream_skip_fn)(void *user, size_t size);
typedef uint64_t (*alpha_stream_size_fn)(void *user);
typedef void (*alpha_stream_close_fn)(void *user);
typedef bool (*alpha_open_file_fn)(
    void *user,
    const char *path,
    size_t path_len,
    alpha_stream_read_fn *out_read,
    alpha_stream_skip_fn *out_skip,
    alpha_stream_size_fn *out_size,
    alpha_stream_close_fn *out_close,
    void **out_stream_user
);

typedef struct AlphaUfbxStreamCallbacks {
    alpha_stream_read_fn read_fn;
    alpha_stream_skip_fn skip_fn;
    alpha_stream_size_fn size_fn;
    alpha_stream_close_fn close_fn;
    void *stream_user;
    alpha_open_file_fn open_file_fn;
    void *open_file_user;
} AlphaUfbxStreamCallbacks;

typedef struct AlphaUfbxMeshPart {
    int32_t material_index; /* -1 if no material */
    uint32_t tri_offset;    /* offset in triangles */
    uint32_t tri_count;     /* number of triangles */
} AlphaUfbxMeshPart;

typedef struct AlphaUfbxNodeInfo {
    const char *name;
    size_t name_len;
    int32_t parent_index; /* -1 if root or parent missing */
    int32_t mesh_index;   /* -1 if no mesh */
    float node_to_parent[16]; /* column-major 4x4 */
    float geometry_to_node[16]; /* column-major 4x4 */
    bool visible;
    bool is_root;
    bool has_geometry_transform;
    const int32_t *material_indices;
    size_t material_count;
} AlphaUfbxNodeInfo;

typedef struct AlphaUfbxMaterialInfo {
    const char *name;
    size_t name_len;
    float base_color[4];
    float roughness;
    float metallic;
    float emissive[3];
    float opacity;
    bool double_sided;
    int32_t base_color_texture_index; /* -1 if none */
} AlphaUfbxMaterialInfo;

typedef struct AlphaUfbxTextureInfo {
    const char *filename;
    size_t filename_len;
    const char *relative_filename;
    size_t relative_filename_len;
    const uint8_t *content;
    size_t content_len;
} AlphaUfbxTextureInfo;

AlphaUfbxScene *alpha_ufbx_load_stream(
    const AlphaUfbxStreamCallbacks *callbacks,
    const char *hint_filename,
    size_t hint_filename_len,
    bool is_obj,
    uint64_t temp_mem_limit,
    uint64_t result_mem_limit,
    char *err_buf,
    size_t err_buf_len
);

void alpha_ufbx_free(AlphaUfbxScene *scene);

bool alpha_ufbx_has_animations(const AlphaUfbxScene *scene);
size_t alpha_ufbx_node_count(const AlphaUfbxScene *scene);
bool alpha_ufbx_get_node(const AlphaUfbxScene *scene, size_t idx, AlphaUfbxNodeInfo *out);

size_t alpha_ufbx_mesh_count(const AlphaUfbxScene *scene);
bool alpha_ufbx_extract_mesh(
    const AlphaUfbxScene *scene,
    size_t mesh_idx,
    const char **out_name,
    size_t *out_name_len,
    bool *out_has_deformers,
    float **out_positions, /* 3 floats per corner */
    float **out_normals,   /* 3 floats per corner */
    float **out_uvs,       /* 2 floats per corner */
    size_t *out_corner_count,
    AlphaUfbxMeshPart **out_parts,
    size_t *out_part_count
);
void alpha_ufbx_free_extracted_mesh(
    float *positions,
    float *normals,
    float *uvs,
    AlphaUfbxMeshPart *parts
);

size_t alpha_ufbx_material_count(const AlphaUfbxScene *scene);
bool alpha_ufbx_get_material(const AlphaUfbxScene *scene, size_t idx, AlphaUfbxMaterialInfo *out);

size_t alpha_ufbx_texture_count(const AlphaUfbxScene *scene);
bool alpha_ufbx_get_texture(const AlphaUfbxScene *scene, size_t idx, AlphaUfbxTextureInfo *out);

#ifdef __cplusplus
}
#endif

#endif /* ALPHA_UFBX_BRIDGE_H */
