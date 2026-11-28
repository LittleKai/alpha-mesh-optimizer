#include "ufbx_bridge.h"
#include "ufbx.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

struct AlphaUfbxScene {
    ufbx_scene *scene;
    /* Per-node resolved material index tables matching scene->materials */
    int32_t **node_materials;
    size_t *node_material_counts;
};

static void mat_to_col_major(const ufbx_matrix *m, float out[16]) {
    out[0] = (float)m->m00; out[1] = (float)m->m10; out[2] = (float)m->m20; out[3] = 0.0f;
    out[4] = (float)m->m01; out[5] = (float)m->m11; out[6] = (float)m->m21; out[7] = 0.0f;
    out[8] = (float)m->m02; out[9] = (float)m->m12; out[10] = (float)m->m22; out[11] = 0.0f;
    out[12] = (float)m->m03; out[13] = (float)m->m13; out[14] = (float)m->m23; out[15] = 1.0f;
}

static int32_t find_material_index(const ufbx_scene *scene, const ufbx_material *mat) {
    if (!scene || !mat) return -1;
    for (size_t i = 0; i < scene->materials.count; i++) {
        if (scene->materials.data[i] == mat) return (int32_t)i;
    }
    return -1;
}

static int32_t find_texture_index(const ufbx_scene *scene, const ufbx_texture *tex) {
    if (!scene || !tex) return -1;
    for (size_t i = 0; i < scene->textures.count; i++) {
        if (scene->textures.data[i] == tex) return (int32_t)i;
    }
    return -1;
}

static int32_t find_node_index(const ufbx_scene *scene, const ufbx_node *node) {
    if (!scene || !node) return -1;
    for (size_t i = 0; i < scene->nodes.count; i++) {
        if (scene->nodes.data[i] == node) return (int32_t)i;
    }
    return -1;
}

static int32_t find_mesh_index(const ufbx_scene *scene, const ufbx_mesh *mesh) {
    if (!scene || !mesh) return -1;
    for (size_t i = 0; i < scene->meshes.count; i++) {
        if (scene->meshes.data[i] == mesh) return (int32_t)i;
    }
    return -1;
}

static bool bridge_open_file(void *user, ufbx_stream *stream, const char *path, size_t path_len, const ufbx_open_file_info *info) {
    (void)info;
    const AlphaUfbxStreamCallbacks *cb = (const AlphaUfbxStreamCallbacks *)user;
    if (!cb || !cb->open_file_fn) return false;

    alpha_stream_read_fn read_fn = NULL;
    alpha_stream_skip_fn skip_fn = NULL;
    alpha_stream_size_fn size_fn = NULL;
    alpha_stream_close_fn close_fn = NULL;
    void *stream_user = NULL;

    if (!cb->open_file_fn(
            cb->open_file_user,
            path,
            path_len,
            &read_fn,
            &skip_fn,
            &size_fn,
            &close_fn,
            &stream_user)) {
        return false;
    }

    memset(stream, 0, sizeof(*stream));
    stream->read_fn = read_fn;
    stream->skip_fn = skip_fn;
    stream->size_fn = size_fn;
    stream->close_fn = close_fn;
    stream->user = stream_user;
    return true;
}

AlphaUfbxScene *alpha_ufbx_load_stream(
    const AlphaUfbxStreamCallbacks *callbacks,
    const char *hint_filename,
    size_t hint_filename_len,
    bool is_obj,
    uint64_t temp_mem_limit,
    uint64_t result_mem_limit,
    char *err_buf,
    size_t err_buf_len
) {
    if (!callbacks || !callbacks->read_fn) {
        if (err_buf && err_buf_len > 0) {
            snprintf(err_buf, err_buf_len, "Missing ufbx stream callbacks");
        }
        return NULL;
    }

    ufbx_stream stream;
    memset(&stream, 0, sizeof(stream));
    stream.read_fn = callbacks->read_fn;
    stream.skip_fn = callbacks->skip_fn;
    stream.size_fn = callbacks->size_fn;
    stream.close_fn = callbacks->close_fn;
    stream.user = callbacks->stream_user;

    ufbx_load_opts opts = { 0 };
    opts.temp_allocator.memory_limit = (size_t)temp_mem_limit;
    opts.result_allocator.memory_limit = (size_t)result_mem_limit;
    opts.target_axes = ufbx_axes_right_handed_y_up;
    opts.target_unit_meters = 1.0f;
    opts.space_conversion = UFBX_SPACE_CONVERSION_TRANSFORM_ROOT;
    opts.generate_missing_normals = true;
    opts.normalize_normals = true;
    opts.ignore_missing_external_files = true;

    if (hint_filename && hint_filename_len > 0) {
        opts.filename.data = hint_filename;
        opts.filename.length = hint_filename_len;
    }

    if (is_obj) {
        opts.file_format = UFBX_FILE_FORMAT_OBJ;
        opts.obj_unit_meters = 1.0f;
        opts.obj_axes = ufbx_axes_right_handed_y_up;
        opts.obj_search_mtl_by_filename = true;
    }

    if (callbacks->open_file_fn) {
        opts.load_external_files = true;
        opts.open_file_cb.fn = bridge_open_file;
        opts.open_file_cb.user = (void *)callbacks;
    } else {
        opts.load_external_files = false;
    }

    ufbx_error uerr;
    memset(&uerr, 0, sizeof(uerr));
    ufbx_scene *raw_scene = ufbx_load_stream(&stream, &opts, &uerr);
    if (!raw_scene) {
        if (err_buf && err_buf_len > 0) {
            char formatted[512];
            ufbx_format_error(formatted, sizeof(formatted), &uerr);
            snprintf(err_buf, err_buf_len, "%s", formatted);
        }
        return NULL;
    }

    AlphaUfbxScene *wrapper = (AlphaUfbxScene *)calloc(1, sizeof(AlphaUfbxScene));
    if (!wrapper) {
        ufbx_free_scene(raw_scene);
        if (err_buf && err_buf_len > 0) {
            snprintf(err_buf, err_buf_len, "Out of memory allocating AlphaUfbxScene");
        }
        return NULL;
    }
    wrapper->scene = raw_scene;

    size_t n_count = raw_scene->nodes.count;
    if (n_count > 0) {
        wrapper->node_materials = (int32_t **)calloc(n_count, sizeof(int32_t *));
        wrapper->node_material_counts = (size_t *)calloc(n_count, sizeof(size_t));
        if (wrapper->node_materials && wrapper->node_material_counts) {
            for (size_t i = 0; i < n_count; i++) {
                const ufbx_node *nd = raw_scene->nodes.data[i];
                size_t mc = nd->materials.count;
                wrapper->node_material_counts[i] = mc;
                if (mc > 0) {
                    wrapper->node_materials[i] = (int32_t *)malloc(mc * sizeof(int32_t));
                    if (wrapper->node_materials[i]) {
                        for (size_t k = 0; k < mc; k++) {
                            wrapper->node_materials[i][k] = find_material_index(raw_scene, nd->materials.data[k]);
                        }
                    }
                }
            }
        }
    }

    return wrapper;
}

void alpha_ufbx_free(AlphaUfbxScene *scene) {
    if (!scene) return;
    if (scene->node_materials) {
        size_t n_count = scene->scene ? scene->scene->nodes.count : 0;
        for (size_t i = 0; i < n_count; i++) {
            free(scene->node_materials[i]);
        }
        free(scene->node_materials);
    }
    free(scene->node_material_counts);
    if (scene->scene) {
        ufbx_free_scene(scene->scene);
    }
    free(scene);
}

bool alpha_ufbx_has_animations(const AlphaUfbxScene *scene) {
    if (!scene || !scene->scene) return false;
    const ufbx_scene *s = scene->scene;
    return s->anim_stacks.count > 0 || s->skin_deformers.count > 0 || s->blend_deformers.count > 0;
}

size_t alpha_ufbx_node_count(const AlphaUfbxScene *scene) {
    return (scene && scene->scene) ? scene->scene->nodes.count : 0;
}

bool alpha_ufbx_get_node(const AlphaUfbxScene *scene, size_t idx, AlphaUfbxNodeInfo *out) {
    if (!scene || !scene->scene || !out || idx >= scene->scene->nodes.count) return false;
    const ufbx_scene *s = scene->scene;
    const ufbx_node *nd = s->nodes.data[idx];

    memset(out, 0, sizeof(*out));
    out->name = nd->name.data;
    out->name_len = nd->name.length;
    out->parent_index = find_node_index(s, nd->parent);
    out->mesh_index = find_mesh_index(s, nd->mesh);
    mat_to_col_major(&nd->node_to_parent, out->node_to_parent);
    mat_to_col_major(&nd->geometry_to_node, out->geometry_to_node);
    out->visible = nd->visible;
    out->is_root = nd->is_root;
    out->has_geometry_transform = nd->has_geometry_transform;
    out->material_indices = (scene->node_materials && scene->node_materials[idx]) ? scene->node_materials[idx] : NULL;
    out->material_count = scene->node_material_counts ? scene->node_material_counts[idx] : 0;
    return true;
}

size_t alpha_ufbx_mesh_count(const AlphaUfbxScene *scene) {
    return (scene && scene->scene) ? scene->scene->meshes.count : 0;
}

bool alpha_ufbx_extract_mesh(
    const AlphaUfbxScene *scene,
    size_t mesh_idx,
    const char **out_name,
    size_t *out_name_len,
    bool *out_has_deformers,
    float **out_positions,
    float **out_normals,
    float **out_uvs,
    size_t *out_corner_count,
    AlphaUfbxMeshPart **out_parts,
    size_t *out_part_count
) {
    if (!scene || !scene->scene || mesh_idx >= scene->scene->meshes.count) return false;
    const ufbx_scene *s = scene->scene;
    const ufbx_mesh *mesh = s->meshes.data[mesh_idx];

    *out_name = mesh->name.data;
    *out_name_len = mesh->name.length;
    *out_has_deformers = mesh->skin_deformers.count > 0 || mesh->blend_deformers.count > 0;
    *out_positions = NULL;
    *out_normals = NULL;
    *out_uvs = NULL;
    *out_corner_count = 0;
    *out_parts = NULL;
    *out_part_count = 0;

    if (!mesh->vertex_position.exists || mesh->num_triangles == 0) {
        return true;
    }

    size_t total_tris = mesh->num_triangles;
    size_t total_corners = total_tris * 3;
    float *pos = (float *)malloc(total_corners * 3 * sizeof(float));
    float *nrm = (float *)malloc(total_corners * 3 * sizeof(float));
    float *uv = (float *)malloc(total_corners * 2 * sizeof(float));

    size_t num_parts = mesh->material_parts.count > 0 ? mesh->material_parts.count : 1;
    AlphaUfbxMeshPart *parts = (AlphaUfbxMeshPart *)calloc(num_parts, sizeof(AlphaUfbxMeshPart));
    uint32_t *tri_indices = (uint32_t *)malloc(mesh->max_face_triangles * 3 * sizeof(uint32_t));

    if (!pos || !nrm || !uv || !parts || (!tri_indices && mesh->max_face_triangles > 0)) {
        free(pos);
        free(nrm);
        free(uv);
        free(parts);
        free(tri_indices);
        return false;
    }

    size_t written_tris = 0;
    if (mesh->material_parts.count > 0) {
        size_t part_out_idx = 0;
        for (size_t pi = 0; pi < mesh->material_parts.count; pi++) {
            const ufbx_mesh_part *mp = &mesh->material_parts.data[pi];
            if (mp->num_triangles == 0) continue;

            const ufbx_material *mat = (mp->index < mesh->materials.count) ? mesh->materials.data[mp->index] : NULL;
            parts[part_out_idx].material_index = find_material_index(s, mat);
            parts[part_out_idx].tri_offset = (uint32_t)written_tris;

            uint32_t part_tris = 0;
            for (size_t fi = 0; fi < mp->face_indices.count; fi++) {
                uint32_t face_idx = mp->face_indices.data[fi];
                if (face_idx >= mesh->faces.count) continue;
                ufbx_face face = mesh->faces.data[face_idx];
                uint32_t n_tris = ufbx_triangulate_face(tri_indices, mesh->max_face_triangles * 3, mesh, face);
                for (uint32_t ti = 0; ti < n_tris; ti++) {
                    if (written_tris >= total_tris) break;
                    for (uint32_t c = 0; c < 3; c++) {
                        uint32_t corner = tri_indices[ti * 3 + c];
                        size_t dst = written_tris * 3 + c;
                        ufbx_vec3 p = ufbx_get_vertex_vec3(&mesh->vertex_position, corner);
                        pos[dst * 3 + 0] = (float)p.x;
                        pos[dst * 3 + 1] = (float)p.y;
                        pos[dst * 3 + 2] = (float)p.z;

                        if (mesh->vertex_normal.exists) {
                            ufbx_vec3 nv = ufbx_get_vertex_vec3(&mesh->vertex_normal, corner);
                            nrm[dst * 3 + 0] = (float)nv.x;
                            nrm[dst * 3 + 1] = (float)nv.y;
                            nrm[dst * 3 + 2] = (float)nv.z;
                        } else {
                            nrm[dst * 3 + 0] = 0.0f;
                            nrm[dst * 3 + 1] = 1.0f;
                            nrm[dst * 3 + 2] = 0.0f;
                        }

                        if (mesh->vertex_uv.exists) {
                            ufbx_vec2 tv = ufbx_get_vertex_vec2(&mesh->vertex_uv, corner);
                            uv[dst * 2 + 0] = (float)tv.x;
                            uv[dst * 2 + 1] = (float)tv.y;
                        } else {
                            uv[dst * 2 + 0] = 0.0f;
                            uv[dst * 2 + 1] = 0.0f;
                        }
                    }
                    written_tris++;
                    part_tris++;
                }
            }
            parts[part_out_idx].tri_count = part_tris;
            if (part_tris > 0) {
                part_out_idx++;
            }
        }
        *out_part_count = part_out_idx;
    } else {
        parts[0].material_index = mesh->materials.count > 0 ? find_material_index(s, mesh->materials.data[0]) : -1;
        parts[0].tri_offset = 0;
        for (size_t fi = 0; fi < mesh->faces.count; fi++) {
            ufbx_face face = mesh->faces.data[fi];
            uint32_t n_tris = ufbx_triangulate_face(tri_indices, mesh->max_face_triangles * 3, mesh, face);
            for (uint32_t ti = 0; ti < n_tris; ti++) {
                if (written_tris >= total_tris) break;
                for (uint32_t c = 0; c < 3; c++) {
                    uint32_t corner = tri_indices[ti * 3 + c];
                    size_t dst = written_tris * 3 + c;
                    ufbx_vec3 p = ufbx_get_vertex_vec3(&mesh->vertex_position, corner);
                    pos[dst * 3 + 0] = (float)p.x;
                    pos[dst * 3 + 1] = (float)p.y;
                    pos[dst * 3 + 2] = (float)p.z;

                    if (mesh->vertex_normal.exists) {
                        ufbx_vec3 nv = ufbx_get_vertex_vec3(&mesh->vertex_normal, corner);
                        nrm[dst * 3 + 0] = (float)nv.x;
                        nrm[dst * 3 + 1] = (float)nv.y;
                        nrm[dst * 3 + 2] = (float)nv.z;
                    } else {
                        nrm[dst * 3 + 0] = 0.0f;
                        nrm[dst * 3 + 1] = 1.0f;
                        nrm[dst * 3 + 2] = 0.0f;
                    }

                    if (mesh->vertex_uv.exists) {
                        ufbx_vec2 tv = ufbx_get_vertex_vec2(&mesh->vertex_uv, corner);
                        uv[dst * 2 + 0] = (float)tv.x;
                        uv[dst * 2 + 1] = (float)tv.y;
                    } else {
                        uv[dst * 2 + 0] = 0.0f;
                        uv[dst * 2 + 1] = 0.0f;
                    }
                }
                written_tris++;
            }
        }
        parts[0].tri_count = (uint32_t)written_tris;
        *out_part_count = written_tris > 0 ? 1 : 0;
    }

    free(tri_indices);
    *out_positions = pos;
    *out_normals = nrm;
    *out_uvs = uv;
    *out_corner_count = written_tris * 3;
    *out_parts = parts;
    return true;
}

void alpha_ufbx_free_extracted_mesh(
    float *positions,
    float *normals,
    float *uvs,
    AlphaUfbxMeshPart *parts
) {
    free(positions);
    free(normals);
    free(uvs);
    free(parts);
}

size_t alpha_ufbx_material_count(const AlphaUfbxScene *scene) {
    return (scene && scene->scene) ? scene->scene->materials.count : 0;
}

bool alpha_ufbx_get_material(const AlphaUfbxScene *scene, size_t idx, AlphaUfbxMaterialInfo *out) {
    if (!scene || !scene->scene || !out || idx >= scene->scene->materials.count) return false;
    const ufbx_scene *s = scene->scene;
    const ufbx_material *mat = s->materials.data[idx];

    memset(out, 0, sizeof(*out));
    out->name = mat->name.data;
    out->name_len = mat->name.length;

    out->base_color[0] = 0.65f;
    out->base_color[1] = 0.67f;
    out->base_color[2] = 0.70f;
    out->base_color[3] = 1.0f;
    if (mat->pbr.base_color.has_value) {
        out->base_color[0] = (float)mat->pbr.base_color.value_vec4.x;
        out->base_color[1] = (float)mat->pbr.base_color.value_vec4.y;
        out->base_color[2] = (float)mat->pbr.base_color.value_vec4.z;
    } else if (mat->fbx.diffuse_color.has_value) {
        out->base_color[0] = (float)mat->fbx.diffuse_color.value_vec4.x;
        out->base_color[1] = (float)mat->fbx.diffuse_color.value_vec4.y;
        out->base_color[2] = (float)mat->fbx.diffuse_color.value_vec4.z;
    }

    float opacity = 1.0f;
    if (mat->pbr.opacity.has_value) {
        opacity = (float)mat->pbr.opacity.value_real;
    } else if (mat->fbx.transparency_factor.has_value) {
        /* FBX transparency_factor: 0 = opaque, 1 = transparent */
        float tf = (float)mat->fbx.transparency_factor.value_real;
        if (tf >= 0.0f && tf <= 1.0f) opacity = 1.0f - tf;
    }
    if (opacity < 0.0f) opacity = 0.0f;
    if (opacity > 1.0f) opacity = 1.0f;
    out->opacity = opacity;
    out->base_color[3] = opacity;

    out->roughness = mat->pbr.roughness.has_value ? (float)mat->pbr.roughness.value_real : 0.65f;
    out->metallic = mat->pbr.metalness.has_value ? (float)mat->pbr.metalness.value_real : 0.0f;
    if (mat->pbr.emission_color.has_value) {
        float ef = mat->pbr.emission_factor.has_value ? (float)mat->pbr.emission_factor.value_real : 1.0f;
        out->emissive[0] = (float)mat->pbr.emission_color.value_vec3.x * ef;
        out->emissive[1] = (float)mat->pbr.emission_color.value_vec3.y * ef;
        out->emissive[2] = (float)mat->pbr.emission_color.value_vec3.z * ef;
    }
    out->double_sided = mat->features.double_sided.enabled && mat->features.double_sided.is_explicit;

    const ufbx_texture *tex = NULL;
    if (mat->pbr.base_color.texture) {
        tex = mat->pbr.base_color.texture;
    } else if (mat->fbx.diffuse_color.texture) {
        tex = mat->fbx.diffuse_color.texture;
    }
    out->base_color_texture_index = find_texture_index(s, tex);
    return true;
}

size_t alpha_ufbx_texture_count(const AlphaUfbxScene *scene) {
    return (scene && scene->scene) ? scene->scene->textures.count : 0;
}

bool alpha_ufbx_get_texture(const AlphaUfbxScene *scene, size_t idx, AlphaUfbxTextureInfo *out) {
    if (!scene || !scene->scene || !out || idx >= scene->scene->textures.count) return false;
    const ufbx_texture *tex = scene->scene->textures.data[idx];
    memset(out, 0, sizeof(*out));
    out->filename = tex->filename.data;
    out->filename_len = tex->filename.length;
    out->relative_filename = tex->relative_filename.data;
    out->relative_filename_len = tex->relative_filename.length;
    out->content = (const uint8_t *)tex->content.data;
    out->content_len = tex->content.size;
    return true;
}
