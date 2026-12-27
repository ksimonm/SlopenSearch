package httpapi

import (
	"bytes"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
	"encoding/xml"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strings"
	"time"
)

type s3RepoConfig struct {
	bucket    string
	basePath  string
	endpoint  string
	region    string
	accessKey string
	secretKey string
	pathStyle bool
	compress  bool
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
	return &s3RepoConfig{
		bucket:    bucket,
		basePath:  basePath,
		endpoint:  endpoint,
		region:    region,
		accessKey: accessKey,
		secretKey: secretKey,
		pathStyle: pathStyle,
		compress:  compress,
	}, nil
}

func (c *s3RepoConfig) objectURL(key, rawQuery string) string {
	var base string
	if c.pathStyle {
		base = c.endpoint + "/" + c.bucket
	} else {
		u, err := url.Parse(c.endpoint)
		if err == nil {
			base = u.Scheme + "://" + c.bucket + "." + u.Host
		} else {
			base = c.endpoint + "/" + c.bucket
		}
	}
	if key != "" {
		base += "/" + strings.TrimLeft(key, "/")
	}
	if rawQuery != "" {
		base += "?" + rawQuery
	}
	return base
}

func hmacSHA256(key, data []byte) []byte {
	h := hmac.New(sha256.New, key)
	h.Write(data)
	return h.Sum(nil)
}

func sha256Hex(data []byte) string {
	sum := sha256.Sum256(data)
	return hex.EncodeToString(sum[:])
}

func (c *s3RepoConfig) signAndDo(method, key, rawQuery string, body []byte) (*http.Response, error) {
	fullURL := c.objectURL(key, rawQuery)
	var rdr io.Reader
	if len(body) > 0 {
		rdr = bytes.NewReader(body)
	}
	req, err := http.NewRequest(method, fullURL, rdr)
	if err != nil {
		return nil, err
	}
	now := time.Now().UTC()
	amzDate := now.Format("20060102T150405Z")
	dateStamp := now.Format("20060102")
	payloadHash := sha256Hex(body)

	req.Header.Set("x-amz-date", amzDate)
	req.Header.Set("x-amz-content-sha256", payloadHash)
	if c.accessKey != "" && c.secretKey != "" {
		canonicalURI := req.URL.EscapedPath()
		if canonicalURI == "" {
			canonicalURI = "/"
		}
		canonicalQuery := strings.ReplaceAll(req.URL.Query().Encode(), "+", "%20")
		canonicalHeaders := fmt.Sprintf("host:%s\nx-amz-content-sha256:%s\nx-amz-date:%s\n",
			req.URL.Host, payloadHash, amzDate)
		signedHeaders := "host;x-amz-content-sha256;x-amz-date"
		canonicalReq := strings.Join([]string{
			method,
			canonicalURI,
			canonicalQuery,
			canonicalHeaders,
			signedHeaders,
			payloadHash,
		}, "\n")
		scope := fmt.Sprintf("%s/%s/s3/aws4_request", dateStamp, c.region)
		stringToSign := strings.Join([]string{
			"AWS4-HMAC-SHA256",
			amzDate,
			scope,
			sha256Hex([]byte(canonicalReq)),
		}, "\n")
		kDate := hmacSHA256([]byte("AWS4"+c.secretKey), []byte(dateStamp))
		kRegion := hmacSHA256(kDate, []byte(c.region))
		kService := hmacSHA256(kRegion, []byte("s3"))
		kSigning := hmacSHA256(kService, []byte("aws4_request"))
		sig := hex.EncodeToString(hmacSHA256(kSigning, []byte(stringToSign)))
		req.Header.Set("Authorization", fmt.Sprintf(
			"AWS4-HMAC-SHA256 Credential=%s/%s, SignedHeaders=%s, Signature=%s",
			c.accessKey, scope, signedHeaders, sig,
		))
	}
	client := &http.Client{Timeout: 30 * time.Second}
	return client.Do(req)
}

func (c *s3RepoConfig) putObject(key string, data []byte) error {
	resp, err := c.signAndDo(http.MethodPut, key, "", data)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode >= 300 {
		msg, _ := io.ReadAll(resp.Body)
		return fmt.Errorf("s3 PUT %s returned %d: %s", key, resp.StatusCode, strings.TrimSpace(string(msg)))
	}
	return nil
}

func (c *s3RepoConfig) getObject(key string) ([]byte, bool, error) {
	resp, err := c.signAndDo(http.MethodGet, key, "", nil)
	if err != nil {
		return nil, false, err
	}
	defer resp.Body.Close()
	if resp.StatusCode == http.StatusNotFound {
		return nil, false, nil
	}
	if resp.StatusCode >= 300 {
		msg, _ := io.ReadAll(resp.Body)
		return nil, false, fmt.Errorf("s3 GET %s returned %d: %s", key, resp.StatusCode, strings.TrimSpace(string(msg)))
	}
	b, err := io.ReadAll(resp.Body)
	return b, true, err
}

func (c *s3RepoConfig) deleteObject(key string) error {
	resp, err := c.signAndDo(http.MethodDelete, key, "", nil)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode >= 300 && resp.StatusCode != http.StatusNotFound {
		msg, _ := io.ReadAll(resp.Body)
		return fmt.Errorf("s3 DELETE %s returned %d: %s", key, resp.StatusCode, strings.TrimSpace(string(msg)))
	}
	return nil
}

type s3ListResult struct {
	IsTruncated           bool   `xml:"IsTruncated"`
	NextContinuationToken string `xml:"NextContinuationToken"`
	Contents              []struct {
		Key string `xml:"Key"`
	} `xml:"Contents"`
}

func (c *s3RepoConfig) listKeys(prefix string) ([]string, error) {
	var keys []string
	token := ""
	for {
		q := url.Values{}
		q.Set("list-type", "2")
		q.Set("prefix", prefix)
		if token != "" {
			q.Set("continuation-token", token)
		}
		resp, err := c.signAndDo(http.MethodGet, "", q.Encode(), nil)
		if err != nil {
			return nil, err
		}
		raw, readErr := io.ReadAll(resp.Body)
		_ = resp.Body.Close()
		if resp.StatusCode >= 300 {
			return nil, fmt.Errorf("s3 LIST returned %d: %s", resp.StatusCode, strings.TrimSpace(string(raw)))
		}
		if readErr != nil {
			return nil, readErr
		}
		var parsed s3ListResult
		if err := xml.Unmarshal(raw, &parsed); err != nil {
			return nil, err
		}
		for _, item := range parsed.Contents {
			keys = append(keys, item.Key)
		}
		if !parsed.IsTruncated || parsed.NextContinuationToken == "" {
			break
		}
		token = parsed.NextContinuationToken
	}
	return keys, nil
}
