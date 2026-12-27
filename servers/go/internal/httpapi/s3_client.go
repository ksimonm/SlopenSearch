package httpapi

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strings"
	"time"

	"github.com/minio/minio-go/v7"
	"github.com/minio/minio-go/v7/pkg/credentials"
)

type s3RepoConfig struct {
	bucket   string
	basePath string
	compress bool
	client   *minio.Client
}

type s3CompatTransport struct {
	base http.RoundTripper
}

func (t s3CompatTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	resp, err := t.base.RoundTrip(req)
	if err == nil && resp != nil && resp.StatusCode == http.StatusOK && resp.Header.Get("Last-Modified") == "" {
		resp.Header.Set("Last-Modified", "Thu, 01 Jan 1970 00:00:00 GMT")
	}
	return resp, err
}

func parseS3RepoConfig(settings map[string]any) (*s3RepoConfig, error) {
	bucket, _ := settings["bucket"].(string)
	bucket = strings.TrimSpace(bucket)
	if bucket == "" {
		return nil, fmt.Errorf("bucket setting is required for [s3] repository")
	}
	basePath, _ := settings["base_path"].(string)
	basePath = strings.Trim(strings.TrimSpace(basePath), "/")
	if basePath != "" {
		basePath += "/"
	}
	endpoint, _ := settings["endpoint"].(string)
	endpoint = strings.TrimRight(strings.TrimSpace(endpoint), "/")
	region, _ := settings["region"].(string)
	region = strings.TrimSpace(region)
	if region == "" {
		region = "us-east-1"
	}
	if endpoint == "" {
		endpoint = fmt.Sprintf("https://s3.%s.amazonaws.com", region)
	}
	if !strings.HasPrefix(endpoint, "http://") && !strings.HasPrefix(endpoint, "https://") {
		proto := "https"
		if p, ok := settings["protocol"].(string); ok && strings.EqualFold(p, "http") {
			proto = "http"
		}
		endpoint = proto + "://" + endpoint
	}
	u, err := url.Parse(endpoint)
	if err != nil || u.Host == "" {
		return nil, fmt.Errorf("invalid endpoint [%s] for [s3] repository", endpoint)
	}
	accessKey, _ := settings["access_key"].(string)
	secretKey, _ := settings["secret_key"].(string)
	pathStyle := true
	if ps, ok := settings["path_style_access"]; ok {
		switch v := ps.(type) {
		case bool:
			pathStyle = v
		case string:
			pathStyle = v != "false"
		}
	}
	compress := true
	if c, ok := settings["compress"]; ok {
		switch v := c.(type) {
		case bool:
			compress = v
		case string:
			compress = v != "false"
		}
	}
	lookup := minio.BucketLookupDNS
	if pathStyle {
		lookup = minio.BucketLookupPath
	}
	var creds *credentials.Credentials
	if accessKey != "" || secretKey != "" {
		creds = credentials.NewStaticV4(accessKey, secretKey, "")
	} else {
		creds = credentials.NewEnvAWS()
	}
	secure := strings.EqualFold(u.Scheme, "https")
	var transport http.RoundTripper
	if tr, err := minio.DefaultTransport(secure); err == nil {
		transport = s3CompatTransport{base: tr}
	}
	client, err := minio.New(u.Host, &minio.Options{
		Creds:        creds,
		Secure:       secure,
		Region:       region,
		BucketLookup: lookup,
		Transport:    transport,
	})
	if err != nil {
		return nil, fmt.Errorf("failed to initialize S3 client: %w", err)
	}
	return &s3RepoConfig{
		bucket:   bucket,
		basePath: basePath,
		compress: compress,
		client:   client,
	}, nil
}

func (c *s3RepoConfig) putObject(key string, data []byte) error {
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	_, err := c.client.PutObject(ctx, c.bucket, strings.TrimLeft(key, "/"), bytes.NewReader(data), int64(len(data)), minio.PutObjectOptions{
		DisableMultipart:     true,
		DisableContentSha256: true,
		SendContentMd5:       true,
	})
	return err
}

func (c *s3RepoConfig) getObject(key string) ([]byte, bool, error) {
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	obj, err := c.client.GetObject(ctx, c.bucket, strings.TrimLeft(key, "/"), minio.GetObjectOptions{})
	if err != nil {
		return nil, false, err
	}
	defer obj.Close()
	data, err := io.ReadAll(obj)
	if err != nil {
		errResp := minio.ToErrorResponse(err)
		if errResp.StatusCode == http.StatusNotFound || errResp.Code == "NoSuchKey" {
			return nil, false, nil
		}
		return nil, false, err
	}
	return data, true, nil
}

func (c *s3RepoConfig) deleteObject(key string) error {
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	err := c.client.RemoveObject(ctx, c.bucket, strings.TrimLeft(key, "/"), minio.RemoveObjectOptions{})
	if err != nil {
		errResp := minio.ToErrorResponse(err)
		if errResp.StatusCode == http.StatusNotFound || errResp.Code == "NoSuchKey" {
			return nil
		}
	}
	return err
}

func (c *s3RepoConfig) listKeys(prefix string) ([]string, error) {
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	var keys []string
	for obj := range c.client.ListObjects(ctx, c.bucket, minio.ListObjectsOptions{
		Prefix:    prefix,
		Recursive: true,
	}) {
		if obj.Err != nil {
			return nil, obj.Err
		}
		keys = append(keys, obj.Key)
	}
	return keys, nil
}
